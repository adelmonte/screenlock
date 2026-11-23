use std::fmt::Write as _;
use std::os::fd::OwnedFd;
use std::time::{Duration, Instant};

use calloop::channel::Sender;
use calloop::timer::{TimeoutAction, Timer};
use calloop::{LoopHandle, RegistrationToken};
use chrono::{Local, Timelike};
use cosmic_text::{FontSystem, SwashCache};
use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState, FrameCallbackData},
    delegate_registry,
    dispatch2::Dispatch2,
    output::{OutputHandler, OutputState},
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    seat::{
        Capability, SeatHandler, SeatState,
        keyboard::{KeyEvent, KeyboardHandler, Keysym, Modifiers, RawModifiers},
        pointer::{
            PointerEvent, PointerEventKind, PointerHandler, cursor_shape::CursorShapeManager,
        },
    },
    session_lock::{
        SessionLock, SessionLockHandler, SessionLockState, SessionLockSurface,
        SessionLockSurfaceConfigure,
    },
    shm::{
        Shm, ShmHandler,
        slot::{Buffer, SlotPool},
    },
};
use wayland_client::{
    Connection, Proxy, QueueHandle,
    globals::GlobalList,
    protocol::{wl_keyboard, wl_output, wl_pointer, wl_seat, wl_shm, wl_surface},
};
use wayland_protocols::wp::{
    cursor_shape::v1::client::wp_cursor_shape_device_v1::{Shape, WpCursorShapeDeviceV1},
    fractional_scale::v1::client::{
        wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1,
        wp_fractional_scale_v1::{self, WpFractionalScaleV1},
    },
    viewporter::client::{wp_viewport::WpViewport, wp_viewporter::WpViewporter},
};

use crate::auth::{self, AuthEvent, Secret};
use crate::config::{Config, PromptStyle};
use crate::render::{Canvas, Rect, Text, union_opt};

/// Clocks updating more often than this, in milliseconds, follow the frame clock.
const FRAME_SYNCED_INTERVAL: u32 = 100;
/// Minimum pointer travel, in logical pixels, that reveals a hidden form.
const IDLE_MOTION_THRESHOLD: f64 = 10.0;
const CARET_BLINK: Duration = Duration::from_millis(600);
const CARET_BLINK_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_BUFFERS: usize = 3;

pub struct App {
    conn: Connection,
    qh: QueueHandle<App>,
    handle: LoopHandle<'static, App>,
    registry: RegistryState,
    compositor: CompositorState,
    output_state: OutputState,
    seat_state: SeatState,
    shm: Shm,
    lock: Option<SessionLock>,
    locked: bool,
    fractional: Option<WpFractionalScaleManagerV1>,
    viewporter: Option<WpViewporter>,
    cursor_shapes: Option<CursorShapeManager>,

    config: Config,
    fonts: FontSystem,
    glyphs: SwashCache,
    surfaces: Vec<LockSurface>,
    keyboards: Vec<wl_keyboard::WlKeyboard>,
    pointers: Vec<Pointer>,
    focused: Option<wl_surface::WlSurface>,
    modifiers: Modifiers,

    password: Secret,
    busy: bool,
    failed: bool,
    messages: Vec<(String, bool)>,

    hidden: bool,
    last_activity: Instant,
    idle_timer: Option<RegistrationToken>,
    anchor: Option<(wl_surface::WlSurface, f64, f64)>,
    caret_epoch: Instant,
    blink_timer: Option<RegistrationToken>,

    frame_synced: bool,
    pam_service: String,
    user: String,
    auth_tx: Sender<AuthEvent>,
    notify: Option<OwnedFd>,
    pub exit: Option<i32>,
}

struct Pointer {
    pointer: wl_pointer::WlPointer,
    shape: Option<WpCursorShapeDeviceV1>,
    enter_serial: Option<u32>,
}

struct LockSurface {
    output: wl_output::WlOutput,
    lock_surface: SessionLockSurface,
    viewport: Option<WpViewport>,
    fractional: Option<WpFractionalScaleV1>,
    logical: (u32, u32),
    scale120: u32,
    configured: bool,
    canvas: Canvas,
    pool: Option<SlotPool>,
    buffers: Vec<Buf>,
    dirty: Option<Rect>,
    /// Drawn into the canvas but not yet committed to the compositor.
    uncommitted: Option<Rect>,
    frame_pending: bool,
    texts: Option<Texts>,
    layout: Layout,
}

struct Buf {
    buffer: Buffer,
    damage: Option<Rect>,
}

struct Texts {
    scale120: u32,
    clock: Text,
    date: Text,
    warning: Text,
    prompt: Text,
    error: Text,
    messages: Vec<(Text, bool)>,
    dot_advance: f32,
}

#[derive(Default, Clone, Copy)]
struct Layout {
    clock: Rect,
    date: Rect,
    form: Rect,
    entry: Rect,
    underline: Rect,
    status_y: i32,
    status_h: i32,
    messages_y: i32,
    gap: i32,
}

/// User data for protocol objects that never send events.
pub struct NoEvents;

/// User data for a surface's `wp_fractional_scale_v1`.
pub struct FractionalData(wl_surface::WlSurface);

pub struct Setup {
    pub config: Config,
    pub fonts: FontSystem,
    pub pam_service: String,
    pub user: String,
    pub auth_tx: Sender<AuthEvent>,
    pub notify: Option<OwnedFd>,
}

impl App {
    pub fn new(
        conn: Connection,
        globals: &GlobalList,
        qh: QueueHandle<App>,
        handle: LoopHandle<'static, App>,
        setup: Setup,
    ) -> Result<Self, String> {
        let compositor =
            CompositorState::bind(globals, &qh).map_err(|e| format!("wl_compositor: {e}"))?;
        let shm = Shm::bind(globals, &qh).map_err(|e| format!("wl_shm: {e}"))?;
        let frame_synced = setup.config.clock_update_interval < FRAME_SYNCED_INTERVAL;
        let hidden = setup.config.start_hidden;
        let now = Instant::now();
        Ok(Self {
            registry: RegistryState::new(globals),
            output_state: OutputState::new(globals, &qh),
            seat_state: SeatState::new(globals, &qh),
            fractional: globals.bind(&qh, 1..=1, NoEvents).ok(),
            viewporter: globals.bind(&qh, 1..=1, NoEvents).ok(),
            cursor_shapes: CursorShapeManager::bind(globals, &qh).ok(),
            compositor,
            shm,
            conn,
            qh,
            handle,
            lock: None,
            locked: false,
            config: setup.config,
            fonts: setup.fonts,
            glyphs: SwashCache::new(),
            surfaces: Vec::new(),
            keyboards: Vec::new(),
            pointers: Vec::new(),
            focused: None,
            modifiers: Modifiers::default(),
            password: Secret::new(),
            busy: false,
            failed: false,
            messages: Vec::new(),
            hidden,
            last_activity: now,
            idle_timer: None,
            anchor: None,
            caret_epoch: now,
            blink_timer: None,
            frame_synced,
            pam_service: setup.pam_service,
            user: setup.user,
            auth_tx: setup.auth_tx,
            notify: setup.notify,
            exit: None,
        })
    }

    pub fn lock(&mut self, lock_state: &SessionLockState) -> Result<(), String> {
        let lock = lock_state
            .lock(&self.qh)
            .map_err(|_| "the compositor does not support ext-session-lock-v1".to_string())?;
        self.lock = Some(lock);
        let outputs: Vec<_> = self.output_state.outputs().collect();
        for output in outputs {
            self.add_surface(output);
        }
        if !self.frame_synced {
            self.start_clock_timer();
        }
        if !self.hidden {
            self.touch_activity();
            self.ensure_blink();
        }
        Ok(())
    }

    fn add_surface(&mut self, output: wl_output::WlOutput) {
        let Some(lock) = self.lock.as_ref() else {
            return;
        };
        if self.surfaces.iter().any(|s| s.output == output) {
            return;
        }
        let surface = self.compositor.create_surface(&self.qh);
        let fractional = self
            .fractional
            .as_ref()
            .map(|m| m.get_fractional_scale(&surface, &self.qh, FractionalData(surface.clone())));
        let viewport = self
            .viewporter
            .as_ref()
            .map(|v| v.get_viewport(&surface, &self.qh, NoEvents));
        let lock_surface = lock.create_lock_surface(surface, &output, &self.qh);
        self.surfaces.push(LockSurface {
            output,
            lock_surface,
            viewport,
            fractional,
            logical: (0, 0),
            scale120: 120,
            configured: false,
            canvas: Canvas::new(0, 0),
            pool: None,
            buffers: Vec::new(),
            dirty: None,
            uncommitted: None,
            frame_pending: false,
            texts: None,
            layout: Layout::default(),
        });
    }

    fn surface_index(&self, surface: &wl_surface::WlSurface) -> Option<usize> {
        self.surfaces
            .iter()
            .position(|s| s.lock_surface.wl_surface() == surface)
    }

    /// The surface that shows the password form.
    fn form_surface(&self) -> Option<usize> {
        self.focused
            .as_ref()
            .and_then(|f| self.surface_index(f))
            .or(if self.surfaces.is_empty() {
                None
            } else {
                Some(0)
            })
    }

    fn form_visible_on(&self, idx: usize) -> bool {
        !self.hidden && self.form_surface() == Some(idx)
    }

    fn caret_on(&self) -> bool {
        let elapsed = self.caret_epoch.elapsed();
        elapsed >= CARET_BLINK_TIMEOUT
            || (elapsed.as_millis() / CARET_BLINK.as_millis()).is_multiple_of(2)
    }

    fn now_strings(&self) -> (String, String) {
        let now = Local::now();
        let mut time = String::new();
        let _ = write!(time, "{}", now.format(&self.config.time_format));
        let interval = self.config.clock_update_interval;
        if interval < 1000 {
            let micros = now.nanosecond() % 1_000_000_000 / 1000;
            let _ = if interval < 10 {
                write!(time, ".{:03}", micros / 1000)
            } else if interval < 100 {
                write!(time, ".{:02}", micros / 10_000)
            } else {
                write!(time, ".{}", micros / 100_000)
            };
        }
        let mut date = String::new();
        let _ = write!(date, "{}", now.format(&self.config.date_format));
        (time, date)
    }

    // ---- layout and drawing ------------------------------------------------

    fn physical_size(s: &LockSurface) -> (i32, i32) {
        let (w, h) = s.logical;
        let f = |v: u32| ((v as u64 * s.scale120 as u64 + 60) / 120) as i32;
        (f(w), f(h))
    }

    /// Rebuilds text, layout and buffers for surface `idx`, then marks it fully dirty.
    fn relayout(&mut self, idx: usize) {
        let (time, date) = self.now_strings();
        let status = self.status_strings();
        let prompt = self.config.prompt.clone();
        let theme = self.config.theme.clone();
        let App {
            surfaces,
            fonts,
            messages,
            ..
        } = self;
        let s = &mut surfaces[idx];
        if !s.configured {
            return;
        }
        let (pw, ph) = Self::physical_size(s);
        if s.canvas.width != pw || s.canvas.height != ph {
            s.canvas = Canvas::new(pw, ph);
            s.buffers.clear();
            s.pool = None;
        }
        let scale = s.scale120 as f32 / 120.0;
        let family = theme.font.as_str();

        if s.texts.as_ref().is_none_or(|t| t.scale120 != s.scale120) {
            s.texts = Some(Texts {
                scale120: s.scale120,
                clock: Text::new(fonts, family, theme.clock_size * scale),
                date: Text::new(fonts, family, theme.date_size * scale),
                warning: Text::new(fonts, family, theme.status_size * scale),
                prompt: Text::new(fonts, family, theme.status_size * scale),
                error: Text::new(fonts, family, theme.status_size * scale),
                messages: Vec::new(),
                dot_advance: Text::advance_of(fonts, family, theme.status_size * scale, "●"),
            });
        }
        let texts = s.texts.as_mut().unwrap();
        texts.clock.set(fonts, family, &time);
        texts.date.set(fonts, family, &date);
        texts.warning.set(fonts, family, status.0);
        texts.prompt.set(fonts, family, &prompt);
        texts.error.set(fonts, family, status.1);
        texts.messages = messages
            .iter()
            .map(|(m, is_err)| {
                let mut t = Text::new(fonts, family, theme.status_size * scale);
                t.set(fonts, family, m);
                (t, *is_err)
            })
            .collect();

        let px = |v: f32| (v * scale).round() as i32;
        let gap = px(5.0);
        let entry_h = px(34.0);
        let status_h = px(34.0).max(texts.error.height);
        let form_h = entry_h + gap + status_h;
        let (cw, ch) = (texts.clock.width, texts.clock.height);
        let (dw, dh) = (texts.date.width, texts.date.height);
        let total = ch + dh + px(10.0) + form_h;
        let top = ((ph - total) / 2).max(0);
        let cx = pw / 2;

        let box_w = match theme.input_width {
            Some(w) => px(w),
            None => cw.max(dw).max(px(200.0)),
        }
        .min(pw);
        let form_top = top + ch + dh + px(10.0);
        let entry = Rect::new(cx - box_w / 2, form_top, box_w, entry_h);
        let line = px(1.0).max(1);
        let messages_y = form_top + entry_h + gap + status_h + gap;
        let messages_h: i32 = texts.messages.iter().map(|(t, _)| t.height).sum();

        s.layout = Layout {
            clock: Rect::new(cx - cw / 2, top, cw, ch),
            date: Rect::new(cx - dw / 2, top + ch, dw, dh),
            form: Rect::new(0, form_top, pw, messages_y + messages_h - form_top),
            entry,
            underline: Rect::new(entry.x, entry.bottom() - line, entry.w, line),
            status_y: form_top + entry_h + gap,
            status_h,
            messages_y,
            gap,
        };
        s.dirty = Some(s.canvas.bounds());
        for b in &mut s.buffers {
            b.damage = Some(s.canvas.bounds());
        }
    }

    fn status_strings(&self) -> (&'static str, &'static str) {
        let warning = if self.modifiers.caps_lock {
            "Caps Lock is on"
        } else {
            ""
        };
        let error = if self.failed { "Login failed" } else { "" };
        (warning, error)
    }

    fn mark(&mut self, idx: usize, rect: Rect) {
        let s = &mut self.surfaces[idx];
        let rect = rect.intersect(&s.canvas.bounds());
        s.dirty = union_opt(s.dirty, rect);
    }

    fn mark_form(&mut self, idx: usize) {
        let r = self.surfaces[idx].layout.form;
        self.mark(idx, r);
    }

    fn relayout_all(&mut self) {
        for i in 0..self.surfaces.len() {
            self.relayout(i);
            self.present(i, false);
        }
    }

    fn redraw_forms(&mut self) {
        for i in 0..self.surfaces.len() {
            self.mark_form(i);
            self.present(i, false);
        }
    }

    /// Updates the clock and date texts of surface `idx` from the current time.
    fn tick_texts(&mut self, idx: usize, time: &str, date: &str) {
        let family = self.config.theme.font.clone();
        let App {
            surfaces, fonts, ..
        } = self;
        let s = &mut surfaces[idx];
        let Some(texts) = s.texts.as_mut() else {
            return;
        };
        if texts.date.set(fonts, &family, date) {
            // A date of a new width moves nothing else, but re-centre it.
            let old = s.layout.date;
            let cx = s.canvas.width / 2;
            s.layout.date = Rect::new(
                cx - texts.date.width / 2,
                old.y,
                texts.date.width,
                texts.date.height,
            );
            let r = old.union(&s.layout.date);
            s.dirty = union_opt(s.dirty, r);
        }
        if texts.clock.set(fonts, &family, time) {
            let old = s.layout.clock;
            let cx = s.canvas.width / 2;
            s.layout.clock = Rect::new(
                cx - texts.clock.width / 2,
                old.y,
                texts.clock.width,
                texts.clock.height,
            );
            let r = old.union(&s.layout.clock);
            s.dirty = union_opt(s.dirty, r);
        }
    }

    fn render(&mut self, idx: usize) {
        let visible = self.form_visible_on(idx);
        let caret = visible && !self.busy && self.caret_on();
        let chars = self.password.char_count();
        let prompt_style = self.config.prompt_style;
        let placeholder = chars == 0 && !self.busy;
        let theme = &self.config.theme;
        let App {
            surfaces,
            fonts,
            glyphs,
            ..
        } = self;
        let s = &mut surfaces[idx];
        let Some(clip) = s.dirty.take() else { return };
        let Some(texts) = s.texts.as_ref() else {
            return;
        };
        let l = s.layout;
        let c = &mut s.canvas;

        c.fill(clip, theme.background.with_alpha(255), clip);
        texts.clock.draw(
            c,
            fonts,
            glyphs,
            l.clock.x,
            l.clock.y,
            theme.foreground,
            clip,
        );
        texts
            .date
            .draw(c, fonts, glyphs, l.date.x, l.date.y, theme.foreground, clip);

        if visible {
            c.fill(l.underline, theme.underline, clip);
            let scale = s.scale120 as f32 / 120.0;
            let pad = (8.0 * scale).round() as i32;
            let py = l.entry.y + (l.entry.h - texts.prompt.height) / 2;
            match prompt_style {
                PromptStyle::Placeholder if placeholder => {
                    let x = l.entry.x + pad;
                    texts
                        .prompt
                        .draw(c, fonts, glyphs, x, py, theme.prompt, clip);
                }
                PromptStyle::Label => {
                    let x = l.entry.x - l.gap * 2 - texts.prompt.width;
                    texts
                        .prompt
                        .draw(c, fonts, glyphs, x, py, theme.prompt, clip);
                }
                PromptStyle::Placeholder => {}
            }
            if caret {
                let max = (l.entry.w - 2 * pad).max(0) as f32;
                let offset = (chars as f32 * texts.dot_advance).min(max) as i32;
                let h = (theme.status_size * 1.3 * scale).round() as i32;
                let w = (scale.round() as i32).max(1);
                let y = l.entry.y + (l.entry.h - h) / 2;
                c.fill(
                    Rect::new(l.entry.x + pad + offset, y, w, h),
                    theme.caret,
                    clip,
                );
            }
            let spacing = if texts.warning.width > 0 && texts.error.width > 0 {
                l.gap * 2
            } else {
                0
            };
            let total = texts.warning.width + spacing + texts.error.width;
            let mut x = c.width / 2 - total / 2;
            let y = l.status_y + (l.status_h - texts.error.height) / 2;
            texts
                .warning
                .draw(c, fonts, glyphs, x, y, theme.foreground, clip);
            x += texts.warning.width + spacing;
            texts.error.draw(c, fonts, glyphs, x, y, theme.error, clip);

            let mut y = l.messages_y;
            for (t, is_err) in &texts.messages {
                let color = if *is_err {
                    theme.error
                } else {
                    theme.foreground
                };
                t.draw(c, fonts, glyphs, c.width / 2 - t.width / 2, y, color, clip);
                y += t.height;
            }
        }

        for b in &mut s.buffers {
            b.damage = union_opt(b.damage, clip);
        }
        s.uncommitted = union_opt(s.uncommitted, clip);
    }

    /// Draws pending changes and commits them. With `force`, commits even
    /// when nothing changed so the frame callback chain keeps running.
    fn present(&mut self, idx: usize, force: bool) {
        {
            let s = &self.surfaces[idx];
            if !s.configured || s.texts.is_none() {
                return;
            }
            if s.frame_pending && !force {
                return;
            }
        }
        if self.surfaces[idx].dirty.is_some() {
            self.render(idx);
        }
        let App {
            surfaces, shm, qh, ..
        } = self;
        let s = &mut surfaces[idx];
        let surface = s.lock_surface.wl_surface().clone();
        let (w, h) = (s.canvas.width, s.canvas.height);

        let mut attached = false;
        if s.uncommitted.is_some() {
            if s.pool.is_none() {
                match SlotPool::new((w * h * 4) as usize * 2, shm) {
                    Ok(pool) => s.pool = Some(pool),
                    Err(err) => {
                        warn!("cannot create shm pool: {err}");
                        return;
                    }
                }
            }
            let pool = s.pool.as_mut().unwrap();
            let mut chosen = None;
            for (i, b) in s.buffers.iter_mut().enumerate() {
                if let Some(canvas) = b.buffer.canvas(pool) {
                    if let Some(d) = b.damage {
                        s.canvas.copy_to(canvas, d);
                    }
                    chosen = Some(i);
                    break;
                }
            }
            if chosen.is_none() && s.buffers.len() < MAX_BUFFERS {
                match pool.create_buffer(w, h, w * 4, wl_shm::Format::Argb8888) {
                    Ok((buffer, canvas)) => {
                        s.canvas.copy_to(canvas, s.canvas.bounds());
                        s.buffers.push(Buf {
                            buffer,
                            damage: Some(s.canvas.bounds()),
                        });
                        chosen = Some(s.buffers.len() - 1);
                    }
                    Err(err) => warn!("cannot create buffer: {err}"),
                }
            }
            if let Some(i) = chosen {
                let b = &mut s.buffers[i];
                // The buffer's own backlog covers everything since the
                // previous commit, so reporting it is always enough.
                let damage = b.damage.take().unwrap_or(s.canvas.bounds());
                if b.buffer.attach_to(&surface).is_ok() {
                    surface.damage_buffer(damage.x, damage.y, damage.w, damage.h);
                    s.uncommitted = None;
                    attached = true;
                } else {
                    b.damage = Some(s.canvas.bounds());
                }
            }
        }

        // Nothing new to show: only keep the frame clock going when asked,
        // or when a change is waiting for a buffer to be released.
        if !attached && !force && s.uncommitted.is_none() {
            return;
        }
        if attached {
            match s.viewport.as_ref() {
                Some(vp) => vp.set_destination(s.logical.0 as i32, s.logical.1 as i32),
                None => surface.set_buffer_scale((s.scale120 / 120).max(1) as i32),
            }
        }
        // A single outstanding callback per surface; a second one would start
        // a parallel redraw loop.
        if !s.frame_pending {
            surface.frame(qh, FrameCallbackData(surface.clone()));
            s.frame_pending = true;
        }
        surface.commit();
    }

    // ---- timers ------------------------------------------------------------

    fn start_clock_timer(&mut self) {
        let interval = self.config.clock_update_interval.max(1) as i64;
        let delay = move || {
            let now = Local::now().timestamp_millis();
            let next = (now / interval + 1) * interval;
            Duration::from_millis((next - now).max(1) as u64)
        };
        let timer = Timer::from_duration(delay());
        let res = self.handle.insert_source(timer, move |_, _, app| {
            let (time, date) = app.now_strings();
            for i in 0..app.surfaces.len() {
                app.tick_texts(i, &time, &date);
                app.present(i, false);
            }
            TimeoutAction::ToDuration(delay())
        });
        if let Err(err) = res {
            warn!("cannot start clock timer: {err}");
        }
    }

    fn touch_activity(&mut self) {
        self.last_activity = Instant::now();
        if !self.config.idle_hide || self.hidden || self.idle_timer.is_some() {
            return;
        }
        let timeout = Duration::from_secs(self.config.idle_timeout as u64);
        let timer = Timer::from_deadline(self.last_activity + timeout);
        let res = self.handle.insert_source(timer, move |_, _, app| {
            if app.hidden {
                app.idle_timer = None;
                return TimeoutAction::Drop;
            }
            let deadline = app.last_activity + timeout;
            let now = Instant::now();
            if now < deadline {
                return TimeoutAction::ToInstant(deadline);
            }
            if app.busy {
                return TimeoutAction::ToInstant(now + timeout);
            }
            app.idle_timer = None;
            app.hide_form();
            TimeoutAction::Drop
        });
        match res {
            Ok(token) => self.idle_timer = Some(token),
            Err(err) => warn!("cannot start idle timer: {err}"),
        }
    }

    fn ensure_blink(&mut self) {
        if self.blink_timer.is_some() {
            return;
        }
        let elapsed = self.caret_epoch.elapsed();
        if elapsed >= CARET_BLINK_TIMEOUT {
            return;
        }
        let step = CARET_BLINK.as_millis() as u64;
        let next = move |epoch: Instant| {
            let ms = epoch.elapsed().as_millis() as u64;
            epoch + Duration::from_millis((ms / step + 1) * step)
        };
        let timer = Timer::from_deadline(next(self.caret_epoch));
        let res = self.handle.insert_source(timer, move |_, _, app| {
            if let Some(i) = app.form_surface()
                && app.form_visible_on(i)
            {
                app.mark_form(i);
                app.present(i, false);
            }
            if app.hidden || app.caret_epoch.elapsed() >= CARET_BLINK_TIMEOUT + CARET_BLINK {
                app.blink_timer = None;
                return TimeoutAction::Drop;
            }
            TimeoutAction::ToInstant(next(app.caret_epoch))
        });
        match res {
            Ok(token) => self.blink_timer = Some(token),
            Err(err) => warn!("cannot start caret timer: {err}"),
        }
    }

    fn reset_caret(&mut self) {
        self.caret_epoch = Instant::now();
        self.ensure_blink();
    }

    // ---- idle hiding -------------------------------------------------------

    fn show_form(&mut self) {
        if self.hidden {
            self.hidden = false;
            self.reset_caret();
            self.redraw_forms();
            self.update_cursors();
        }
        self.touch_activity();
    }

    fn hide_form(&mut self) {
        if self.hidden {
            return;
        }
        self.hidden = true;
        self.redraw_forms();
        self.update_cursors();
    }

    fn update_cursors(&self) {
        for p in &self.pointers {
            let Some(serial) = p.enter_serial else {
                continue;
            };
            if self.hidden {
                p.pointer.set_cursor(serial, None, 0, 0);
            } else if let Some(shape) = &p.shape {
                shape.set_shape(
                    serial,
                    if self.busy {
                        Shape::Wait
                    } else {
                        Shape::Default
                    },
                );
            }
        }
    }

    // ---- input -------------------------------------------------------------

    fn handle_key(&mut self, event: KeyEvent, repeat: bool) {
        if !repeat {
            // Opening the lid or pressing the power button to resume sends WakeUp.
            if event.keysym == Keysym::XF86_WakeUp {
                return;
            }
            self.show_form();
        }
        if self.busy {
            return;
        }
        let m = self.modifiers;
        let edited = match event.keysym {
            Keysym::Return | Keysym::KP_Enter | Keysym::ISO_Enter => {
                if !repeat && !self.password.is_empty() {
                    self.submit();
                }
                false
            }
            Keysym::BackSpace if m.ctrl => {
                self.password.clear();
                true
            }
            Keysym::BackSpace => {
                self.password.pop();
                true
            }
            Keysym::Escape => {
                self.password.clear();
                true
            }
            Keysym::u | Keysym::U if m.ctrl => {
                self.password.clear();
                true
            }
            _ if m.ctrl || m.alt || m.logo => false,
            _ => match event.utf8.as_deref() {
                Some(text) if !text.is_empty() && !text.chars().any(char::is_control) => {
                    self.password.push_str(text);
                    true
                }
                _ => false,
            },
        };
        if edited {
            self.reset_caret();
            if let Some(i) = self.form_surface() {
                self.mark_form(i);
                self.present(i, false);
            }
        }
    }

    fn submit(&mut self) {
        self.busy = true;
        self.failed = false;
        self.messages.clear();
        let password = self.password.take();
        auth::spawn_check(
            self.pam_service.clone(),
            self.user.clone(),
            password,
            self.auth_tx.clone(),
        );
        self.update_cursors();
        self.relayout_all();
    }

    pub fn on_auth(&mut self, event: AuthEvent) {
        match event {
            AuthEvent::Info(msg) => {
                self.messages.push((msg, false));
                self.relayout_all();
            }
            AuthEvent::Error(msg) => {
                self.messages.push((msg, true));
                self.relayout_all();
            }
            AuthEvent::Done(true) => self.unlock(),
            AuthEvent::Done(false) => {
                self.busy = false;
                self.failed = true;
                self.reset_caret();
                self.touch_activity();
                self.update_cursors();
                self.relayout_all();
            }
        }
    }

    fn handle_motion(&mut self, surface: &wl_surface::WlSurface, x: f64, y: f64) {
        if !self.hidden {
            // Keep the anchor current so it is where the pointer was left when
            // the form goes idle.
            self.anchor = Some((surface.clone(), x, y));
            self.touch_activity();
            return;
        }
        // Waking an output delivers a motion event at the unchanged pointer
        // position. Measure travel against the frozen anchor rather than the
        // previous event, so slow movement still accumulates past the threshold.
        match &self.anchor {
            Some((s, ax, ay)) if s == surface => {
                let (dx, dy) = (x - ax, y - ay);
                if dx * dx + dy * dy >= IDLE_MOTION_THRESHOLD * IDLE_MOTION_THRESHOLD {
                    self.show_form();
                }
            }
            _ => self.anchor = Some((surface.clone(), x, y)),
        }
    }

    // ---- lock lifecycle ----------------------------------------------------

    pub fn unlock(&mut self) {
        if let Some(lock) = self.lock.take() {
            lock.unlock();
        }
        self.surfaces.clear();
        let _ = self.conn.roundtrip();
        if let Some(cmd) = self.config.unlock_command.clone() {
            spawn_command(&cmd);
        }
        self.exit = Some(0);
    }

    /// Ends the process on a signal: unlocks if locked, otherwise just exits.
    pub fn on_signal(&mut self) {
        if self.locked {
            self.unlock();
        } else {
            self.exit = Some(1);
        }
    }

    fn notify_locked(&mut self) {
        if let Some(fd) = self.notify.take() {
            let mut f = std::fs::File::from(fd);
            let _ = std::io::Write::write_all(&mut f, b"1");
        }
    }
}

pub fn spawn_command(cmd: &str) {
    match std::process::Command::new("sh")
        .arg("-c")
        .arg(cmd)
        .stdin(std::process::Stdio::null())
        .spawn()
    {
        Ok(mut child) => {
            let _ = std::thread::Builder::new()
                .name("reaper".into())
                .spawn(move || child.wait());
        }
        Err(err) => warn!("running `{cmd}` failed: {err}"),
    }
}

// ---- protocol handlers -----------------------------------------------------

impl SessionLockHandler for App {
    fn locked(&mut self, _: &Connection, _: &QueueHandle<Self>, _: SessionLock) {
        self.locked = true;
        debug!("locked");
        self.notify_locked();
        if let Some(cmd) = self.config.lock_command.clone() {
            spawn_command(&cmd);
        }
    }

    fn finished(&mut self, _: &Connection, _: &QueueHandle<Self>, _: SessionLock) {
        if self.locked {
            warn!("the compositor ended the lock");
        } else {
            warn!("failed to lock the session (is another locker running?)");
        }
        self.lock = None;
        self.exit = Some(1);
    }

    fn configure(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        surface: SessionLockSurface,
        configure: SessionLockSurfaceConfigure,
        _: u32,
    ) {
        let Some(idx) = self.surface_index(surface.wl_surface()) else {
            return;
        };
        let s = &mut self.surfaces[idx];
        s.logical = (configure.new_size.0.max(1), configure.new_size.1.max(1));
        s.configured = true;
        self.relayout(idx);
        self.present(idx, true);
    }
}

impl CompositorHandler for App {
    fn scale_factor_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        factor: i32,
    ) {
        if self.fractional.is_some() {
            return;
        }
        if let Some(idx) = self.surface_index(surface) {
            self.set_scale120(idx, factor.max(1) as u32 * 120);
        }
    }

    fn transform_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: wl_output::Transform,
    ) {
    }

    fn frame(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        _: u32,
    ) {
        let Some(idx) = self.surface_index(surface) else {
            return;
        };
        self.surfaces[idx].frame_pending = false;
        if self.frame_synced {
            // A timer running out of step with the display repeats or skips digits.
            let (time, date) = self.now_strings();
            self.tick_texts(idx, &time, &date);
            self.present(idx, true);
        } else if self.surfaces[idx].dirty.is_some() || self.surfaces[idx].uncommitted.is_some() {
            self.present(idx, false);
        }
    }

    fn surface_enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }

    fn surface_leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }
}

impl App {
    fn set_scale120(&mut self, idx: usize, scale120: u32) {
        let s = &mut self.surfaces[idx];
        if s.scale120 == scale120 {
            return;
        }
        s.scale120 = scale120.max(1);
        self.relayout(idx);
        self.present(idx, true);
    }
}

impl Dispatch2<WpFractionalScaleV1, App> for FractionalData {
    fn event(
        &self,
        app: &mut App,
        _: &WpFractionalScaleV1,
        event: wp_fractional_scale_v1::Event,
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event
            && let Some(idx) = app.surface_index(&self.0)
        {
            app.set_scale120(idx, scale);
        }
    }
}

macro_rules! no_events {
    ($($iface:ty),*) => {$(
        impl Dispatch2<$iface, App> for NoEvents {
            fn event(&self, _: &mut App, _: &$iface, _: <$iface as Proxy>::Event, _: &Connection, _: &QueueHandle<App>) {}
        }
    )*};
}
no_events!(WpFractionalScaleManagerV1, WpViewporter, WpViewport);

impl OutputHandler for App {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }

    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, output: wl_output::WlOutput) {
        self.add_surface(output);
    }

    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}

    fn output_destroyed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        output: wl_output::WlOutput,
    ) {
        if let Some(idx) = self.surfaces.iter().position(|s| s.output == output) {
            let s = self.surfaces.remove(idx);
            if self.focused.as_ref() == Some(s.lock_surface.wl_surface()) {
                self.focused = None;
            }
            if let Some(vp) = &s.viewport {
                vp.destroy();
            }
            if let Some(fs) = &s.fractional {
                fs.destroy();
            }
            drop(s);
            self.relayout_all();
        }
    }
}

impl SeatHandler for App {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seat_state
    }

    fn new_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}

    fn new_capability(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        cap: Capability,
    ) {
        match cap {
            Capability::Keyboard => {
                let res = self.seat_state.get_keyboard_with_repeat(
                    qh,
                    &seat,
                    None,
                    self.handle.clone(),
                    Box::new(|app, _, event| app.handle_key(event, true)),
                );
                match res {
                    Ok(kb) => self.keyboards.push(kb),
                    Err(err) => warn!("cannot get keyboard: {err}"),
                }
            }
            Capability::Pointer => match self.seat_state.get_pointer(qh, &seat) {
                Ok(pointer) => {
                    let shape = self
                        .cursor_shapes
                        .as_ref()
                        .map(|m| m.get_shape_device(&pointer, qh));
                    self.pointers.push(Pointer {
                        pointer,
                        shape,
                        enter_serial: None,
                    });
                }
                Err(err) => warn!("cannot get pointer: {err}"),
            },
            _ => {}
        }
    }

    fn remove_capability(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        cap: Capability,
    ) {
        let owned_by = |kb: &wl_keyboard::WlKeyboard| {
            kb.data::<smithay_client_toolkit::seat::keyboard::KeyboardData<App, ()>>()
                .map(|d| d.seat() == &seat)
        };
        match cap {
            Capability::Keyboard => self.keyboards.retain(|kb| {
                if owned_by(kb).unwrap_or(false) {
                    kb.release();
                    false
                } else {
                    true
                }
            }),
            Capability::Pointer => self.pointers.retain(|p| {
                let mine = p
                    .pointer
                    .data::<smithay_client_toolkit::seat::pointer::PointerData<()>>()
                    .is_some_and(|d| d.seat() == &seat);
                if mine {
                    if let Some(shape) = &p.shape {
                        shape.destroy();
                    }
                    p.pointer.release();
                }
                !mine
            }),
            _ => {}
        }
    }

    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
}

impl KeyboardHandler for App {
    fn enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        surface: &wl_surface::WlSurface,
        _: u32,
        _: &[u32],
        _: &[Keysym],
    ) {
        if self.focused.as_ref() != Some(surface) {
            let old = self.form_surface();
            self.focused = Some(surface.clone());
            let new = self.form_surface();
            if old != new {
                for i in [old, new].into_iter().flatten() {
                    self.mark_form(i);
                    self.present(i, false);
                }
            }
        }
    }

    fn leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: &wl_surface::WlSurface,
        _: u32,
    ) {
    }

    fn press_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        event: KeyEvent,
    ) {
        self.handle_key(event, false);
    }

    fn repeat_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        event: KeyEvent,
    ) {
        self.handle_key(event, true);
    }

    fn release_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        _: KeyEvent,
    ) {
    }

    fn update_modifiers(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        modifiers: Modifiers,
        _: RawModifiers,
        _: u32,
    ) {
        let caps_changed = self.modifiers.caps_lock != modifiers.caps_lock;
        self.modifiers = modifiers;
        if caps_changed {
            self.relayout_all();
        }
    }
}

impl PointerHandler for App {
    fn pointer_frame(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        pointer: &wl_pointer::WlPointer,
        events: &[PointerEvent],
    ) {
        for event in events {
            match event.kind {
                PointerEventKind::Enter { serial } => {
                    if let Some(p) = self.pointers.iter_mut().find(|p| &p.pointer == pointer) {
                        p.enter_serial = Some(serial);
                    }
                    self.update_cursors();
                }
                PointerEventKind::Leave { .. } => {
                    if let Some(p) = self.pointers.iter_mut().find(|p| &p.pointer == pointer) {
                        p.enter_serial = None;
                    }
                }
                PointerEventKind::Motion { .. } => {
                    self.handle_motion(&event.surface, event.position.0, event.position.1);
                }
                _ => {}
            }
        }
    }
}

impl ShmHandler for App {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl ProvidesRegistryState for App {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry
    }
    registry_handlers![OutputState, SeatState];
}

delegate_registry!(App);
smithay_client_toolkit::delegate_dispatch2!(App);
