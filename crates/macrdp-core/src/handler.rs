use ironrdp_server::{KeyboardEvent, MouseEvent, RdpServerInputHandler};
use macrdp_input::{KeyboardInjector, KeyboardMappings, MouseButton, MouseInjector};
use std::sync::{Arc, Mutex, RwLock};
use crate::callbacks::{RecordedKey, ServerEventHandler};

/// Maps RDP desktop coordinates to macOS logical coordinates.
///
/// Uses the captured content bounds inside the RDP desktop, excluding any bars.
/// Formula: `mac = (rdp - content_origin) × cg_logical ÷ content_size`.
#[derive(Debug, Clone)]
pub struct MouseCoordMapper(Arc<Mutex<CoordState>>);

#[derive(Debug)]
struct CoordState {
    logical_w: f64,
    logical_h: f64,
    rdp_w: f64,
    rdp_h: f64,
    content_rect: Option<(f64, f64, f64, f64)>,
    displays: Vec<macrdp_capture::DisplayGeometry>,
}

impl MouseCoordMapper {
    pub fn new(logical_w: u16, logical_h: u16, rdp_w: u16, rdp_h: u16) -> Self {
        tracing::info!(
            logical_w, logical_h, rdp_w, rdp_h,
            "MouseCoordMapper initialized"
        );
        Self(Arc::new(Mutex::new(CoordState {
            logical_w: logical_w as f64,
            logical_h: logical_h as f64,
            rdp_w: rdp_w.max(1) as f64,
            rdp_h: rdp_h.max(1) as f64,
            content_rect: None,
            displays: Vec::new(),
        })))
    }

    pub fn map(&self, rdp_x: u16, rdp_y: u16) -> (i32, i32) {
        let (x, y) = self.pointer(None, rdp_x.into(), rdp_y.into());
        (x.floor() as i32, y.floor() as i32)
    }

    // Keep sub-point precision until injection: two one-pixel moves on a 2x
    // display must advance one logical point, including over negative origins.
    fn pointer(&self, origin: Option<(f64, f64)>, x: i32, y: i32) -> (f64, f64) {
        let s = self.0.lock().unwrap();
        if s.displays.is_empty() {
            let (px, py, pw, ph) = s.content_rect.unwrap_or((0.0, 0.0, s.rdp_w, s.rdp_h));
            let (mx, my) = match origin {
                Some((ox, oy)) => (ox + f64::from(x) * s.logical_w / pw, oy + f64::from(y) * s.logical_h / ph),
                None => ((f64::from(x) - px) * s.logical_w / pw, (f64::from(y) - py) * s.logical_h / ph),
            };
            return (mx.clamp(0.0, (s.logical_w - 1.0).max(0.0)),
                my.clamp(0.0, (s.logical_h - 1.0).max(0.0)));
        }
        let project = |x: f64, y: f64, to_pixels: bool| {
            // Gaps and letterbox bars clamp to the nearest visible display.
            let (source, target, cx, cy, _) = s.displays.iter().map(|d| {
                let (src, dst) = if to_pixels { (d.logical, d.pixels) } else { (d.pixels, d.logical) };
                // A Retina display's last pixel is half a logical point from
                // the edge. Keep that position for the next relative move.
                let (dx, dy) = if to_pixels { (src.2 / dst.2, src.3 / dst.3) } else { (1.0, 1.0) };
                let cx = x.clamp(src.0, src.0 + (src.2 - dx).max(0.0));
                let cy = y.clamp(src.1, src.1 + (src.3 - dy).max(0.0));
                (src, dst, cx, cy, (cx - x).powi(2) + (cy - y).powi(2))
            }).min_by(|a, b| a.4.total_cmp(&b.4)).unwrap();
            (
                target.0 + (cx - source.0) * target.2 / source.2,
                target.1 + (cy - source.1) * target.3 / source.3,
            )
        };
        let (px, py) = origin.map_or((0.0, 0.0), |(x, y)| project(x, y, true));
        project(px + f64::from(x), py + f64::from(y), false)
    }

    /// RDP pixels per macOS logical point (horizontal).
    pub fn scale(&self) -> f64 {
        let s = self.0.lock().unwrap();
        s.displays.first().map_or(s.rdp_w / s.logical_w.max(1.0), |d| d.pixels.2 / d.logical.2)
    }

    pub fn update_displays(&self, displays: &[macrdp_capture::DisplayGeometry]) {
        let mut state = self.0.lock().unwrap();
        if !displays.is_empty() {
            let left = displays.iter().map(|d| d.logical.0).fold(f64::INFINITY, f64::min);
            let top = displays.iter().map(|d| d.logical.1).fold(f64::INFINITY, f64::min);
            state.logical_w = displays.iter().map(|d| d.logical.0 + d.logical.2).fold(f64::NEG_INFINITY, f64::max) - left;
            state.logical_h = displays.iter().map(|d| d.logical.1 + d.logical.3).fold(f64::NEG_INFINITY, f64::max) - top;
        }
        state.displays = displays.to_vec();
    }

    pub fn logical_size(&self) -> (u16, u16) {
        let s = self.0.lock().unwrap();
        (s.logical_w as u16, s.logical_h as u16)
    }

    /// Both coordinate spaces come from the same frame and are checked at capture.
    pub fn update_capture_geometry(
        &self,
        content_rect: Option<(f64, f64, f64, f64)>,
        logical_size: Option<(f64, f64)>,
    ) {
        let mut s = self.0.lock().unwrap();
        let (logical_w, logical_h) = logical_size.unwrap_or((s.logical_w, s.logical_h));
        if s.content_rect != content_rect || s.logical_w != logical_w || s.logical_h != logical_h {
            s.logical_w = logical_w;
            s.logical_h = logical_h;
            s.content_rect = content_rect;
            tracing::debug!(
                "Mouse mapping updated: logical={}x{}, rdp={}x{}, content_pixels={content_rect:?}",
                s.logical_w, s.logical_h, s.rdp_w, s.rdp_h,
            );
        }
    }

    pub fn update_rdp_size(&self, rdp_w: u16, rdp_h: u16) {
        let mut s = self.0.lock().unwrap();
        let old_w = s.rdp_w;
        let old_h = s.rdp_h;
        s.rdp_w = rdp_w.max(1) as f64;
        s.rdp_h = rdp_h.max(1) as f64;
        s.content_rect = None;
        s.displays.clear();
        tracing::info!(
            new_rdp_w = rdp_w, new_rdp_h = rdp_h,
            old_rdp_w = old_w, old_rdp_h = old_h,
            logical_w = s.logical_w, logical_h = s.logical_h,
            "MouseCoordMapper: RDP desktop size updated"
        );
    }
}

/// Bridges RDP input events to macOS CGEvent injection
pub struct MacInputHandler {
    keyboard: Option<KeyboardInjector>,
    mouse: Option<MouseInjector>,
    last_mouse: Option<(f64, f64)>,
    coord_mapper: MouseCoordMapper,
    keyboard_mappings: Arc<RwLock<KeyboardMappings>>,
    keyboard_recording: Arc<Mutex<Option<u32>>>,
    recording_session: Option<u32>,
    events: Option<Arc<dyn ServerEventHandler>>,
    display_target: Option<tokio::sync::watch::Sender<macrdp_capture::DisplayTarget>>,
    held_keys: std::collections::HashSet<u16>,
    display_keys: std::collections::HashSet<u16>,
}

impl MacInputHandler {
    pub fn new(coord_mapper: MouseCoordMapper) -> Self {
        let keyboard = KeyboardInjector::new()
            .map_err(|e| tracing::error!("Failed to create keyboard injector: {e}"))
            .ok();
        let mouse = MouseInjector::new()
            .map_err(|e| tracing::error!("Failed to create mouse injector: {e}"))
            .ok();

        if keyboard.is_none() || mouse.is_none() {
            tracing::warn!(
                "Input injection may fail — ensure Accessibility permission is granted"
            );
        }

        Self {
            keyboard,
            mouse,
            last_mouse: None,
            coord_mapper,
            keyboard_mappings: Arc::new(RwLock::new(KeyboardMappings::default())),
            keyboard_recording: Arc::new(Mutex::new(None)),
            recording_session: None,
            events: None,
            display_target: None,
            held_keys: Default::default(),
            display_keys: Default::default(),
        }
    }

    pub fn with_display_target(mut self, target: tokio::sync::watch::Sender<macrdp_capture::DisplayTarget>) -> Self {
        self.display_target = Some(target);
        self
    }

    pub fn with_keyboard_recording(
        mut self,
        recording: Arc<Mutex<Option<u32>>>,
        events: Arc<dyn ServerEventHandler>,
    ) -> Self {
        self.keyboard_recording = recording;
        self.events = Some(events);
        self
    }

    pub fn with_keyboard_mappings(mut self, mappings: Arc<RwLock<KeyboardMappings>>) -> Self {
        self.keyboard_mappings = mappings;
        self
    }
}

impl RdpServerInputHandler for MacInputHandler {
    fn keyboard(&mut self, event: KeyboardEvent) {
        let session = *self.keyboard_recording.lock().unwrap();
        if session != self.recording_session {
            self.held_keys.clear();
            self.display_keys.clear();
            if let Some(kb) = &mut self.keyboard {
                if let Err(error) = kb.release_for_recording() {
                    tracing::warn!(%error, "Failed to release keyboard input for recording");
                }
            }
            self.recording_session = session;
        }
        if let Some(session) = session {
            let (key, pressed) = match event {
                KeyboardEvent::Pressed { code, extended } | KeyboardEvent::Released { code, extended } => {
                    let scancode = u16::from(code) | if extended { 0x100 } else { 0 };
                    let key = macrdp_input::KEY_OPTIONS.iter().find(|key| key.scancode == scancode);
                    (key.map(|key| key.id), matches!(event, KeyboardEvent::Pressed { .. }))
                }
                KeyboardEvent::UnicodePressed(_) => (None, true),
                KeyboardEvent::UnicodeReleased(_) => (None, false),
                KeyboardEvent::Synchronize(_) => return,
            };
            if let Some(events) = &self.events {
                events.on_recorded_key(RecordedKey { session, key, pressed });
            }
            return;
        }
        if matches!(event, KeyboardEvent::Synchronize(_)) {
            self.held_keys.clear();
            self.display_keys.clear();
        } else if let KeyboardEvent::Pressed { code, extended } | KeyboardEvent::Released { code, extended } = event {
            let scan = u16::from(code) | if extended { 0x100 } else { 0 };
            let pressed = matches!(event, KeyboardEvent::Pressed { .. });
            if !pressed {
                self.held_keys.remove(&scan);
                if self.display_keys.remove(&scan) { return; }
            } else {
                let fresh = self.held_keys.insert(scan);
                let control = self.held_keys.contains(&0x1d) || self.held_keys.contains(&0x11d);
                let alt = self.held_keys.contains(&0x38) || self.held_keys.contains(&0x138);
                let shift = self.held_keys.contains(&0x2a) || self.held_keys.contains(&0x36);
                let meta = self.held_keys.contains(&0x15b) || self.held_keys.contains(&0x15c);
                if self.display_keys.contains(&scan) { return; }
                if fresh && control && alt && shift && !meta && (0x02..=0x0b).contains(&scan) {
                    if let Some(tx) = &self.display_target {
                        let target = if scan == 0x0b { Some(macrdp_capture::DisplayTarget::All) } else {
                            macrdp_capture::list_displays().ok().and_then(|displays| displays.get((scan - 2) as usize)
                                .map(|d| macrdp_capture::DisplayTarget::Display { uuid: d.uuid.clone() }))
                        };
                        if let Some(target) = target {
                            tx.send_replace(target);
                            self.display_keys.insert(scan);
                            return;
                        }
                    }
                }
            }
        }
        let Some(kb) = &mut self.keyboard else { return };

        let result = match event {
            KeyboardEvent::Pressed { code, extended } => kb.inject_mapped_key(code, extended, true, &self.keyboard_mappings.read().unwrap()),
            KeyboardEvent::Released { code, extended } => kb.inject_mapped_key(code, extended, false, &self.keyboard_mappings.read().unwrap()),
            KeyboardEvent::UnicodePressed(ch) => kb.inject_unicode(ch, true),
            KeyboardEvent::UnicodeReleased(ch) => kb.inject_unicode(ch, false),
            KeyboardEvent::Synchronize(flags) => kb.synchronize(flags.bits() & 0x04 != 0),
        };

        if let Err(e) = result {
            tracing::warn!("Keyboard injection failed: {e}");
        }
    }

    fn release_all(&mut self) {
        self.held_keys.clear();
        self.display_keys.clear();
        if let Some(mouse) = &mut self.mouse {
            let (x, y) = self.last_mouse.take().unwrap_or_default();
            mouse.set_keyboard_modifiers(self.keyboard.as_ref());
            mouse.release_all(x.floor() as i32, y.floor() as i32);
        }
        if let Some(keyboard) = &mut self.keyboard {
            if let Err(error) = keyboard.release_all() {
                tracing::warn!(%error, "Failed to release keyboard input");
            }
        }
    }

    fn mouse_at(&mut self, event: MouseEvent, x: u16, y: u16) {
        if !matches!(event, MouseEvent::Move { .. } | MouseEvent::VerticalScroll { .. } | MouseEvent::Scroll { .. }) {
            self.last_mouse = Some(self.coord_mapper.pointer(None, x.into(), y.into()));
        }
        self.mouse(event);
    }

    fn mouse(&mut self, event: MouseEvent) {
        let Some(m) = &mut self.mouse else { return };
        m.set_keyboard_modifiers(self.keyboard.as_ref());
        use MouseEvent::*;
        let result = match event {
            Move { x, y } => {
                let point = self.coord_mapper.pointer(None, x.into(), y.into());
                self.last_mouse = Some(point);
                m.move_to(point.0.floor() as i32, point.1.floor() as i32)
            }
            RelMove { x, y } => {
                let origin = self.last_mouse.map_or_else(MouseInjector::location, Ok);
                origin.and_then(|origin| {
                    let point = self.coord_mapper.pointer(Some(origin), x, y);
                    self.last_mouse = Some(point);
                    m.move_relative(point.0.floor() as i32, point.1.floor() as i32, x, y)
                })
            }
            VerticalScroll { value } => m.scroll(value, 0),
            Scroll { x, y } => m.scroll(
                y.clamp(i16::MIN.into(), i16::MAX.into()) as i16,
                x.clamp(i16::MIN.into(), i16::MAX.into()) as i16,
            ),
            button => {
                let (button, pressed) = match button {
                    LeftPressed => (MouseButton::Left, true),
                    LeftReleased => (MouseButton::Left, false),
                    RightPressed => (MouseButton::Right, true),
                    RightReleased => (MouseButton::Right, false),
                    MiddlePressed => (MouseButton::Middle, true),
                    MiddleReleased => (MouseButton::Middle, false),
                    Button4Pressed => (MouseButton::Button4, true),
                    Button4Released => (MouseButton::Button4, false),
                    Button5Pressed => (MouseButton::Button5, true),
                    Button5Released => (MouseButton::Button5, false),
                    _ => unreachable!(),
                };
                // A relative click can arrive before the first move, while the
                // host pointer is still on a display outside the selection.
                let point = self.last_mouse.map_or_else(
                    || MouseInjector::location().map(|p| self.coord_mapper.pointer(Some(p), 0, 0)),
                    Ok,
                );
                point.and_then(|(x, y)| {
                    self.last_mouse = Some((x, y));
                    m.button_event(button, pressed, x.floor() as i32, y.floor() as i32)
                })
            }
        };

        if let Err(e) = result {
            tracing::warn!("Mouse injection failed: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_shortcut_switches_without_native_input_and_ignores_key_repeat() {
        let (target, mut changes) = tokio::sync::watch::channel(macrdp_capture::DisplayTarget::Primary);
        let mut input = MacInputHandler {
            keyboard: None, mouse: None, last_mouse: None,
            coord_mapper: MouseCoordMapper::new(1920, 1080, 1920, 1080),
            keyboard_mappings: Arc::new(RwLock::new(KeyboardMappings::default())),
            keyboard_recording: Arc::new(Mutex::new(None)), recording_session: None,
            events: None, display_target: Some(target), held_keys: Default::default(), display_keys: Default::default(),
        };
        for code in [0x1d, 0x38, 0x2a, 0x0b] {
            input.keyboard(KeyboardEvent::Pressed { code, extended: false });
        }
        assert_eq!(*changes.borrow_and_update(), macrdp_capture::DisplayTarget::All);
        input.keyboard(KeyboardEvent::Pressed { code: 0x0b, extended: false });
        assert!(!changes.has_changed().unwrap());
        input.keyboard(KeyboardEvent::Released { code: 0x0b, extended: false });
        assert!(input.display_keys.is_empty());
        input.release_all();
        assert!(input.held_keys.is_empty());
        input.keyboard(KeyboardEvent::Pressed { code: 0x0b, extended: false });
        assert!(!changes.has_changed().unwrap(), "a plain zero after reconnect is not a shortcut");
        input.release_all();
        input.keyboard(KeyboardEvent::Pressed { code: 0x5b, extended: true });
        for code in [0x1d, 0x38, 0x2a, 0x0b] {
            input.keyboard(KeyboardEvent::Pressed { code, extended: false });
        }
        assert!(!changes.has_changed().unwrap(), "additional modifiers keep their normal mapping");
        *input.keyboard_recording.lock().unwrap() = Some(1);
        for code in [0x1d, 0x38, 0x2a, 0x0b] {
            input.keyboard(KeyboardEvent::Pressed { code, extended: false });
        }
        assert!(!changes.has_changed().unwrap(), "the mapping recorder owns input while recording");
    }

    #[test]
    fn multi_display_mouse_mapping_uses_each_frames_content_and_signed_global_origin() {
        use macrdp_capture::DisplayGeometry;
        let mapper = MouseCoordMapper::new(3840, 1280, 3840, 2160);
        mapper.update_displays(&[
            DisplayGeometry { pixels: (1920.0, 440.0, 1920.0, 1280.0), logical: (0.0, 0.0, 1920.0, 1280.0) },
            DisplayGeometry { pixels: (0.0, 501.0, 1920.0, 1080.0), logical: (-1920.0, 61.0, 1920.0, 1080.0) },
        ]);
        assert_eq!(mapper.map(2880, 1080), (960, 640));
        assert_eq!(mapper.map(960, 1041), (-960, 601));
        assert_eq!(mapper.map(1919, 1580), (-1, 1140));
        assert_eq!(mapper.pointer(Some((2.0, 500.0)), -8, 1), (-6.0, 501.0));
        assert_eq!(mapper.map(0, 0), (-1920, 61)); // gap clamps to the left display
        // Switching to a portrait display above the primary, with Retina scaling and bars.
        mapper.update_displays(&[DisplayGeometry {
            pixels: (1200.0, 0.0, 1440.0, 2160.0), logical: (100.0, -1080.0, 720.0, 1080.0),
        }]);
        assert_eq!(mapper.map(1920, 1080), (460, -540));
        let first = mapper.pointer(Some((460.0, -540.0)), 1, -1);
        assert_eq!(mapper.pointer(Some(first), 1, -1), (461.0, -541.0));
        assert_eq!(mapper.pointer(Some(first), i32::MIN, i32::MAX), (100.0, -0.5));
        assert_eq!(mapper.map(3839, 2159), (819, -1));
        assert_eq!(mapper.scale(), 2.0);

        mapper.update_displays(&[
            DisplayGeometry { pixels: (0.0, 0.0, 1920.0, 1080.0), logical: (-960.0, 0.0, 960.0, 540.0) },
            DisplayGeometry { pixels: (1920.0, 0.0, 1920.0, 1080.0), logical: (0.0, 0.0, 960.0, 540.0) },
        ]);
        let last_pixel = mapper.pointer(Some((-1.0, 50.0)), 1, 0);
        assert_eq!(mapper.pointer(Some(last_pixel), 1, 0), (0.0, 50.0));
    }

    #[test]
    fn recording_reports_original_remote_keys_before_mapping_or_injection() {
        #[derive(Default)]
        struct Events(Mutex<Vec<RecordedKey>>);
        impl ServerEventHandler for Events {
            fn on_recorded_key(&self, key: RecordedKey) {
                self.0.lock().unwrap().push(key);
            }
        }
        let events = Arc::new(Events::default());
        let recording = Arc::new(Mutex::new(Some(7)));
        // No native injectors are needed to capture input, and no events are posted.
        let mut input = MacInputHandler {
            keyboard: None, mouse: None, last_mouse: None,
            coord_mapper: MouseCoordMapper::new(1920, 1080, 1920, 1080),
            keyboard_mappings: Arc::new(RwLock::new(KeyboardMappings::default())),
            keyboard_recording: Arc::clone(&recording), recording_session: None,
            events: Some(events.clone()),
            display_target: None, held_keys: Default::default(), display_keys: Default::default(),
        };
        input.keyboard(KeyboardEvent::Pressed { code: 0x38, extended: false });
        input.keyboard(KeyboardEvent::Pressed { code: 0x2E, extended: false });
        input.keyboard(KeyboardEvent::Released { code: 0x2E, extended: false });
        input.keyboard(KeyboardEvent::Released { code: 0x38, extended: false });
        input.keyboard(KeyboardEvent::Pressed { code: 0x5C, extended: true });
        input.keyboard(KeyboardEvent::UnicodePressed(0x41));
        let recorded = events.0.lock().unwrap();
        assert_eq!(recorded.iter().map(|key| key.key).collect::<Vec<_>>(),
            [Some("left_alt"), Some("c"), Some("c"), Some("left_alt"), Some("right_meta"), None]);
        assert!(recorded.iter().all(|key| key.session == 7));
        assert!(recorded[0].pressed);
        assert!(!recorded[2].pressed);
        drop(recorded);
        *recording.lock().unwrap() = None;
        input.keyboard(KeyboardEvent::Pressed { code: 0x20, extended: false });
        assert_eq!(events.0.lock().unwrap().len(), 6);
    }


    #[test]
    fn mouse_mapping_excludes_bars_and_clamps_to_the_visible_desktop() {
        let mapper = MouseCoordMapper::new(1920, 1080, 1920, 1440);
        // A 16:9 desktop inside a 4:3 RDP frame has 180-pixel top/bottom bars.
        mapper.update_capture_geometry(Some((0.0, 180.0, 1920.0, 1080.0)), None);
        assert_eq!(mapper.map(320, 180), (320, 0));
        assert_eq!(mapper.map(960, 720), (960, 540));
        assert_eq!(mapper.map(1919, 1259), (1919, 1079));
        assert_eq!(mapper.map(320, 60), (320, 0));
        assert_eq!(mapper.map(320, 1380), (320, 1079));

        // Use the frame's actual origin and size, including non-centered placement.
        mapper.update_rdp_size(1600, 900);
        mapper.update_capture_geometry(Some((100.0, 80.0, 1280.0, 720.0)), None);
        assert_eq!(mapper.map(100, 80), (0, 0));
        assert_eq!(mapper.map(740, 440), (960, 540));
        assert_eq!(mapper.map(0, 440), (0, 540));
        assert_eq!(mapper.map(1599, 440), (1919, 540));

        // The capture boundary converts Retina surface points to output pixels.
        mapper.update_rdp_size(3840, 2160);
        mapper.update_capture_geometry(Some((0.0, 0.0, 3840.0, 2160.0)), None);
        assert_eq!(mapper.map(0, 0), (0, 0));
        assert_eq!(mapper.map(960, 540), (480, 270));
        assert_eq!(mapper.map(1920, 1080), (960, 540));
        assert_eq!(mapper.map(3839, 2159), (1919, 1079));

        mapper.update_rdp_size(3840, 2880);
        mapper.update_capture_geometry(Some((0.0, 360.0, 3840.0, 2160.0)), None);
        assert_eq!(mapper.map(1920, 360), (960, 0));
        assert_eq!(mapper.map(1920, 1440), (960, 540));
        assert_eq!(mapper.map(1920, 2519), (960, 1079));

        // A live display mode change must update the source height as well as bars.
        // These are the observed SCK geometries at a fixed 3840x2160 output size.
        mapper.update_rdp_size(3840, 2160);
        mapper.update_capture_geometry(
            Some((300.0, 0.0, 3240.0, 2160.0)), Some((1920.0, 1280.0)),
        );
        assert_eq!(mapper.map(1920, 1080), (960, 640));
        assert_eq!(mapper.map(1920, 2159), (960, 1279));
        mapper.update_capture_geometry(
            Some((0.0, 0.0, 3840.0, 2160.0)), Some((1920.0, 1080.0)),
        );
        for (rdp_y, mac_y) in [(0, 0), (540, 270), (1080, 540), (1620, 810), (1822, 911), (2159, 1079)] {
            assert_eq!(mapper.map(1920, rdp_y), (960, mac_y));
        }
    }

    #[test]
    fn mouse_mapping_restores_full_frame_for_fallback_and_resize() {
        let mapper = MouseCoordMapper::new(1920, 1080, 3840, 2160);
        assert_eq!(mapper.map(1920, 1080), (960, 540));
        assert_eq!(mapper.map(3839, 2159), (1919, 1079));
        mapper.update_capture_geometry(Some((0.0, 180.0, 1920.0, 1080.0)), None);
        mapper.update_capture_geometry(None, Some((1920.0, 1080.0))); // CoreGraphics
        assert_eq!(mapper.map(1920, 1080), (960, 540));

        mapper.update_capture_geometry(Some((0.0, 180.0, 1920.0, 1080.0)), None);
        mapper.update_rdp_size(2560, 1440);
        assert_eq!(mapper.map(1280, 720), (960, 540));
    }
}
