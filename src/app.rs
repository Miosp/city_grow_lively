use crate::{renderer::Renderer, scene::Scene, window::WindowHandler};
use anyhow::Result;
use std::time::{Duration, Instant};
use tracing::{debug, error, info};
use windows::Win32::Foundation::HWND;

/// Application state that manages the renderer and scene
pub struct App<S: Scene> {
    renderer: Option<Renderer>,
    scene: S,
    last_frame_time: Instant,
    next_frame_time: Instant,
    frame_duration: Duration,
    use_timer_pacer: bool,
    frame_count: u32,
    window_shown: bool,
    dirty_rect_optimization: bool,
}

impl<S: Scene> App<S> {
    pub fn new(scene: S, framerate: u32, dirty_rect_optimization: bool) -> Self {
        let now = Instant::now();
        Self {
            renderer: None,
            scene,
            last_frame_time: now,
            next_frame_time: now,
            frame_duration: if framerate == 0 {
                Duration::ZERO
            } else {
                Duration::from_secs_f64(1.0 / framerate as f64)
            },
            use_timer_pacer: (1..=30).contains(&framerate),
            frame_count: 0,
            window_shown: false,
            dirty_rect_optimization,
        }
    }

    fn ensure_initialized(&mut self, hwnd: HWND, width: u32, height: u32) -> bool {
        if self.renderer.is_some() {
            return true;
        }

        match Renderer::new(hwnd, width, height, true, self.dirty_rect_optimization) {
            // Enable vsync for smooth wallpaper rendering
            Ok(renderer) => {
                debug!(
                    "Renderer initialized successfully with size {}x{}",
                    width, height
                );
                self.renderer = Some(renderer);
                true
            }
            Err(e) => {
                error!("Failed to initialize renderer: {:?}", e);
                false
            }
        }
    }

    fn render_frame(&mut self, advance_sim: bool) -> Result<()> {
        profile_zone!("frame");
        let renderer = self
            .renderer
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("Renderer not initialized"))?;

        // Prepare renderer (must be before begin_draw)
        self.scene.prepare_render(renderer)?;

        renderer.begin_draw();

        if advance_sim && self.scene.is_animating() {
            let now = Instant::now();
            let delta = now.duration_since(self.last_frame_time).as_secs_f32();
            self.last_frame_time = now;
            self.scene.render(renderer, delta)?;
        }

        {
            profile_zone!("end_draw");
            renderer.end_draw()?;
        }

        profile_frame!();

        self.frame_count += 1;
        if self.frame_count.is_multiple_of(60) {
            debug!("Rendered {} frames", self.frame_count);
        }
        Ok(())
    }
}

impl<S: Scene> WindowHandler for App<S> {
    fn on_paint(&mut self, _hwnd: HWND) {}

    fn on_timer(&mut self, hwnd: HWND) {
        let (width, height) = unsafe {
            use windows::Win32::UI::WindowsAndMessaging::GetClientRect;
            let mut rect = windows::Win32::Foundation::RECT::default();
            if GetClientRect(hwnd, &mut rect).is_ok() {
                (
                    (rect.right - rect.left) as u32,
                    (rect.bottom - rect.top) as u32,
                )
            } else {
                (1280, 720)
            }
        };

        if !self.ensure_initialized(hwnd, width, height) {
            unsafe {
                use windows::Win32::UI::WindowsAndMessaging::{
                    MsgWaitForMultipleObjectsEx, MWMO_INPUTAVAILABLE, QS_ALLINPUT,
                };
                MsgWaitForMultipleObjectsEx(None, u32::MAX, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
            }
            return;
        }

        if self.use_timer_pacer {
            use windows::Win32::UI::WindowsAndMessaging::{
                MsgWaitForMultipleObjectsEx, MWMO_INPUTAVAILABLE, QS_ALLINPUT,
            };
            let now = Instant::now();
            if now < self.next_frame_time {
                let remaining_ms = self
                    .next_frame_time
                    .duration_since(now)
                    .as_millis()
                    .min(u32::MAX as u128) as u32
                    + 1;
                unsafe {
                    MsgWaitForMultipleObjectsEx(None, remaining_ms, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
                }
            }
            let now = Instant::now();
            if now >= self.next_frame_time {
                self.next_frame_time = now + self.frame_duration;
                if let Err(e) = self.render_frame(true) {
                    error!("Render error: {:?}", e);
                }
            }
        } else {
            let now = Instant::now();
            let advance = now >= self.next_frame_time;
            if advance {
                self.next_frame_time = now + self.frame_duration;
            }
            if let Err(e) = self.render_frame(advance) {
                error!("Render error: {:?}", e);
            }
        }
    }

    fn on_resize(&mut self, hwnd: HWND, width: u32, height: u32) {
        debug!(width, height, "Window resized");

        // Show window on first resize (after Lively has positioned it)
        if !self.window_shown {
            unsafe {
                use windows::Win32::UI::WindowsAndMessaging::{SW_SHOW, ShowWindow};
                let _ = ShowWindow(hwnd, SW_SHOW);
            }
            self.window_shown = true;
            debug!("Window shown after initial resize");
        }

        // Recreate renderer with new size
        self.renderer = None;

        // Notify scene
        self.scene.on_resize(width, height);

        // Force re-initialization with correct size
        self.ensure_initialized(hwnd, width, height);
    }

    fn on_destroy(&mut self) {
        info!("Application shutting down");
    }
}
