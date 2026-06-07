use anyhow::{Context, Result};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::mem::ManuallyDrop;
use tracing::{debug, info};
use windows::{
    Win32::{
        Foundation::{BOOL, HANDLE, HWND, POINT, RECT},
        Graphics::{
            Direct2D::{
                Common::{
                    D2D_RECT_F, D2D_SIZE_U, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F,
                    D2D1_FIGURE_BEGIN_HOLLOW, D2D1_FIGURE_END_OPEN, D2D1_PIXEL_FORMAT,
                },
                D2D1_ANTIALIAS_MODE_ALIASED, D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
                D2D1_BITMAP_OPTIONS_TARGET, D2D1_BITMAP_PROPERTIES1, D2D1_CAP_STYLE_FLAT,
                D2D1_DEVICE_CONTEXT_OPTIONS_NONE, D2D1_FACTORY_TYPE_SINGLE_THREADED,
                D2D1_PRIMITIVE_BLEND_MIN, D2D1_PRIMITIVE_BLEND_SOURCE_OVER,
                D2D1_STROKE_STYLE_PROPERTIES1, D2D1CreateFactory, ID2D1Bitmap1, ID2D1CommandList,
                ID2D1Device, ID2D1DeviceContext, ID2D1Factory1, ID2D1SolidColorBrush,
                ID2D1StrokeStyle,
            },
            Direct3D::{
                D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL, D3D_FEATURE_LEVEL_10_0,
                D3D_FEATURE_LEVEL_10_1, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
            },
            Direct3D11::{
                D3D11_BOX, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_DEBUG,
                D3D11_SDK_VERSION, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext,
                ID3D11Texture2D,
            },
            DirectComposition::{
                DCompositionCreateDevice, IDCompositionDevice, IDCompositionTarget,
                IDCompositionVisual,
            },
            DirectWrite::{
                DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_WEIGHT_NORMAL, DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
                DWRITE_TEXT_ALIGNMENT_CENTER, DWriteCreateFactory, IDWriteFactory,
                IDWriteTextFormat,
            },
            Dxgi::{
                Common::{
                    DXGI_ALPHA_MODE_PREMULTIPLIED, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC,
                },
                CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_ERROR_DEVICE_REMOVED,
                DXGI_ERROR_DEVICE_RESET, DXGI_PRESENT, DXGI_PRESENT_PARAMETERS, DXGI_SCALING_STRETCH,
                DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT,
                DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL, DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIAdapter1,
                IDXGIDevice, IDXGIFactory1, IDXGIFactory2, IDXGISurface, IDXGISwapChain1,
                IDXGISwapChain2,
            },
        },
        System::Threading::WaitForSingleObjectEx,
    },
    core::{HRESULT, Interface, w},
};
use windows_numerics::Vector2;

use crate::renderer::draw_operation::DrawOperation;

pub mod draw_operation;

/// Number of buffers in the composition swap chain.
/// With the flip model, the back buffer content recurs every SWAP_BUFFER_COUNT presents,
/// which is why dirty-region tracking keeps one pending region per buffer.
const SWAP_BUFFER_COUNT: usize = 2;

/// The region of the render target that changed during a frame.
///
/// Used to copy and present only what actually changed instead of the whole screen.
/// Coordinates are in pixels and may extend slightly past primitive edges to cover stroke width.
#[derive(Clone, Copy)]
enum DirtyRegion {
    Empty,
    Full,
    Rect { l: f32, t: f32, r: f32, b: f32 },
}

impl DirtyRegion {
    fn union(self, other: DirtyRegion) -> DirtyRegion {
        use DirtyRegion::*;
        match (self, other) {
            (Full, _) | (_, Full) => Full,
            (Empty, x) | (x, Empty) => x,
            (Rect { l, t, r, b }, Rect { l: l2, t: t2, r: r2, b: b2 }) => Rect {
                l: l.min(l2),
                t: t.min(t2),
                r: r.max(r2),
                b: b.max(b2),
            },
        }
    }
}

/// Bounding region a single draw operation touches, padded for stroke width.
fn op_dirty_region(op: &DrawOperation) -> DirtyRegion {
    let bounds = |l: f32, t: f32, r: f32, b: f32, thickness: f32| {
        let margin = thickness * 0.5 + 1.0;
        DirtyRegion::Rect {
            l: l.min(r) - margin,
            t: t.min(b) - margin,
            r: l.max(r) + margin,
            b: t.max(b) + margin,
        }
    };
    match op {
        DrawOperation::Line {
            start,
            end,
            thickness,
            ..
        } => bounds(start.X, start.Y, end.X, end.Y, *thickness),
        DrawOperation::Rect {
            rect, thickness, ..
        } => bounds(rect.left, rect.top, rect.right, rect.bottom, *thickness),
        DrawOperation::FilledRect { rect, .. } => {
            bounds(rect.left, rect.top, rect.right, rect.bottom, 0.0)
        }
        DrawOperation::Polyline {
            points, thickness, ..
        } => {
            if points.is_empty() {
                return DirtyRegion::Empty;
            }
            let mut l = points[0].X;
            let mut t = points[0].Y;
            let mut r = points[0].X;
            let mut b = points[0].Y;
            for p in points {
                l = l.min(p.X);
                t = t.min(p.Y);
                r = r.max(p.X);
                b = b.max(p.Y);
            }
            bounds(l, t, r, b, *thickness)
        }
    }
}

/// Low-level rendering backend using Direct2D + DirectComposition
#[allow(dead_code)]
pub struct Renderer {
    // Direct3D11 (foundation for Direct2D)
    d3d_device: ID3D11Device,
    d3d_context: ID3D11DeviceContext,

    // Direct2D
    d2d_factory: ID2D1Factory1,
    d2d_device: ID2D1Device,
    d2d_context: ID2D1DeviceContext,
    d2d_bitmap: ID2D1Bitmap1, // Swap chain's back buffer
    // Intermediate render target for incremental rendering (avoids full scene redraws: 20% GPU → 1% GPU)
    intermediate_bitmap: Option<ID2D1Bitmap1>,

    // Underlying D3D11 textures for efficient GPU-level copying (bypasses D2D pipeline)
    swap_chain_texture: ID3D11Texture2D,
    intermediate_texture: Option<ID3D11Texture2D>,

    // DirectWrite
    dwrite_factory: IDWriteFactory,

    // DirectComposition (for Windows 25H2)
    swap_chain: IDXGISwapChain1,
    composition_device: IDCompositionDevice,
    _composition_target: IDCompositionTarget,
    _composition_visual: IDCompositionVisual,

    // Performance optimization: brush cache (using RefCell for interior mutability)
    brush_cache: RefCell<HashMap<u32, ID2D1SolidColorBrush>>,

    // Stroke style with flat caps (no rounded endpoints)
    flat_cap_stroke_style: ID2D1StrokeStyle,

    // Rendering configuration
    sync_interval: u32, // 0 = no vsync, 1 = vsync enabled

    // Frame-latency waitable object (limits queued frames to reduce latency and GPU power)
    frame_latency_waitable: HANDLE,

    // Dirty-region tracking for partial copy + present (avoids full-screen copy every frame)
    dirty_rect_enabled: bool,
    current_frame_dirty: Cell<DirtyRegion>,
    pending_dirty: RefCell<[DirtyRegion; SWAP_BUFFER_COUNT]>,
    write_index: Cell<usize>,

    // Metadata
    width: u32,
    height: u32,
}

#[allow(dead_code)]
impl Renderer {
    /// Select the best adapter for wallpaper rendering (prefer integrated GPU for power efficiency)
    fn select_adapter() -> Result<IDXGIAdapter1> {
        unsafe {
            let dxgi_factory: IDXGIFactory1 = CreateDXGIFactory1()
                .context("Failed to create DXGI factory for adapter enumeration")?;

            let mut selected_adapter: Option<IDXGIAdapter1> = None;
            let mut adapter_index = 0;

            // Enumerate all adapters
            while let Ok(adapter) = dxgi_factory.EnumAdapters1(adapter_index) {
                let desc = adapter
                    .GetDesc1()
                    .context("Failed to get adapter description")?;

                // Skip software adapters
                if (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0 {
                    adapter_index += 1;
                    continue;
                }

                let adapter_name = String::from_utf16_lossy(&desc.Description);
                let adapter_name = adapter_name.trim_end_matches('\0');
                let dedicated_video_memory_mb = desc.DedicatedVideoMemory / (1024 * 1024);

                debug!(
                    "Found adapter {}: {} ({} MB VRAM)",
                    adapter_index, adapter_name, dedicated_video_memory_mb
                );

                // For wallpaper use, prefer integrated GPU (lower power consumption)
                // Integrated GPUs typically have less dedicated video memory
                // Select the first non-software adapter, preferring ones with less VRAM
                if selected_adapter.is_none() {
                    selected_adapter = Some(adapter.clone());
                } else if dedicated_video_memory_mb < 1024 {
                    // If this looks like an integrated GPU (< 1GB dedicated VRAM),
                    // prefer it over discrete GPUs
                    info!(
                        "Preferring integrated GPU for power efficiency: {}",
                        adapter_name
                    );
                    selected_adapter = Some(adapter.clone());
                }

                adapter_index += 1;
            }

            selected_adapter.context("No suitable graphics adapter found")
        }
    }

    /// Create a new renderer for the given window with specific dimensions
    ///
    /// # Arguments
    /// * `hwnd` - Window handle
    /// * `width` - Initial width
    /// * `height` - Initial height
    /// * `enable_vsync` - Enable vsync (true = lock to display refresh rate, false = unlocked)
    /// * `dirty_rect_enabled` - Copy/present only the changed region each frame instead of the whole screen
    pub fn new(
        hwnd: HWND,
        width: u32,
        height: u32,
        enable_vsync: bool,
        dirty_rect_enabled: bool,
    ) -> Result<Self> {
        unsafe {
            // Step 1: Select best adapter for wallpaper use
            let adapter = Self::select_adapter()?;
            let desc = adapter.GetDesc1()?;
            let adapter_name = String::from_utf16_lossy(&desc.Description);
            let adapter_name = adapter_name.trim_end_matches('\0');
            info!("Using GPU adapter: {}", adapter_name);

            // Step 2: Create D3D11 device (Direct2D requires this)
            let mut device: Option<ID3D11Device> = None;
            let mut context: Option<ID3D11DeviceContext> = None;
            let mut feature_level: D3D_FEATURE_LEVEL = D3D_FEATURE_LEVEL_11_0;

            // Enable debug layer in debug builds for better validation and error messages
            let mut device_flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT;
            if cfg!(debug_assertions) {
                device_flags |= D3D11_CREATE_DEVICE_DEBUG;
                debug!("D3D11 debug layer enabled");
            }

            // Try feature levels in descending order: 11.1, 11.0, 10.1, 10.0
            // This provides broader hardware compatibility
            D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN, // Must use UNKNOWN when providing an adapter
                Default::default(),
                device_flags,
                Some(&[
                    D3D_FEATURE_LEVEL_11_1,
                    D3D_FEATURE_LEVEL_11_0,
                    D3D_FEATURE_LEVEL_10_1,
                    D3D_FEATURE_LEVEL_10_0,
                ]),
                D3D11_SDK_VERSION,
                Some(&mut device as *mut _),
                Some(&mut feature_level),
                Some(&mut context as *mut _),
            )
            .context("Failed to create D3D11 device")?;

            let d3d_device = device.context("D3D11 device is None")?;
            let d3d_context = context.context("D3D11 context is None")?;

            // Log the selected feature level
            let feature_level_str = match feature_level {
                D3D_FEATURE_LEVEL_11_1 => "11.1",
                D3D_FEATURE_LEVEL_11_0 => "11.0",
                D3D_FEATURE_LEVEL_10_1 => "10.1",
                D3D_FEATURE_LEVEL_10_0 => "10.0",
                _ => "Unknown",
            };
            info!("Direct3D Feature Level: {}", feature_level_str);

            // Step 3: Get DXGI device
            let dxgi_device: IDXGIDevice = d3d_device
                .cast::<IDXGIDevice>()
                .context("Failed to get IDXGIDevice from D3D11 device")?;

            // Step 4: Create Direct2D factory
            let d2d_factory: ID2D1Factory1 =
                D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)
                    .context("Failed to create Direct2D factory")?;

            // Step 5: Create Direct2D device
            let d2d_device: ID2D1Device = d2d_factory
                .CreateDevice(&dxgi_device)
                .context("Failed to create Direct2D device")?;

            // Step 6: Create Direct2D device context
            let d2d_context: ID2D1DeviceContext = d2d_device
                .CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)
                .context("Failed to create Direct2D device context")?;

            // Step 7: Get DXGI adapter and factory
            let adapter = dxgi_device
                .GetAdapter()
                .context("Failed to get DXGI adapter")?;
            let factory: IDXGIFactory2 =
                adapter.GetParent().context("Failed to get DXGI factory")?;

            // Step 8: Create composition swap chain
            let swap_chain_desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: width,
                Height: height,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                Stereo: false.into(),
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                // Sequential (not discard) so the back buffer retains prior content, which is
                // required for correct partial updates via dirty rectangles.
                Scaling: DXGI_SCALING_STRETCH,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
                AlphaMode: DXGI_ALPHA_MODE_PREMULTIPLIED,
                Flags: DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT.0 as u32,
            };

            let swap_chain: IDXGISwapChain1 = factory
                .CreateSwapChainForComposition(&dxgi_device, &swap_chain_desc, None)
                .context("Failed to create composition swap chain")?;

            // Limit queued frames to one. Combined with waiting on the latency object before each
            // frame, this caps render-ahead, lowering latency and avoiding wasted GPU work.
            let swap_chain2: IDXGISwapChain2 = swap_chain
                .cast()
                .context("Failed to cast swap chain to IDXGISwapChain2")?;
            swap_chain2
                .SetMaximumFrameLatency(1)
                .context("Failed to set maximum frame latency")?;
            let frame_latency_waitable = swap_chain2.GetFrameLatencyWaitableObject();

            // Step 9: Create Direct2D bitmap from swap chain buffer
            let dxgi_surface: IDXGISurface = swap_chain
                .GetBuffer(0)
                .context("Failed to get swap chain buffer")?;

            let bitmap_properties = D2D1_BITMAP_PROPERTIES1 {
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                },
                dpiX: 96.0,
                dpiY: 96.0,
                bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET | D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
                colorContext: ManuallyDrop::new(None),
            };

            let d2d_bitmap: ID2D1Bitmap1 = d2d_context
                .CreateBitmapFromDxgiSurface(&dxgi_surface, Some(&bitmap_properties))
                .context("Failed to create Direct2D bitmap from DXGI surface")?;

            // Set the swap chain bitmap as the initial render target
            d2d_context.SetTarget(&d2d_bitmap);

            // Extract underlying D3D11 texture for efficient GPU-level copying
            let swap_chain_texture: ID3D11Texture2D = d2d_bitmap
                .GetSurface()
                .context("Failed to get surface from swap chain bitmap")?
                .cast::<ID3D11Texture2D>()
                .context("Failed to cast surface to ID3D11Texture2D")?;

            // Step 10: Create DirectWrite factory
            let dwrite_factory: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)
                .context("Failed to create DirectWrite factory")?;

            // Step 11: Create DirectComposition device
            let composition_device: IDCompositionDevice = DCompositionCreateDevice(&dxgi_device)
                .context("Failed to create DirectComposition device")?;

            // Step 12: Create composition target
            let composition_target: IDCompositionTarget = composition_device
                .CreateTargetForHwnd(hwnd, true)
                .context("Failed to create composition target")?;

            // Step 13: Create composition visual
            let composition_visual: IDCompositionVisual = composition_device
                .CreateVisual()
                .context("Failed to create composition visual")?;

            // Step 14: Wire up composition tree
            composition_visual
                .SetContent(&swap_chain)
                .context("Failed to set swap chain as visual content")?;

            composition_target
                .SetRoot(&composition_visual)
                .context("Failed to set visual as composition root")?;

            composition_device
                .Commit()
                .context("Failed to commit composition changes")?;

            // Step 15: Create stroke style with flat caps for pixel-perfect lines
            let stroke_props = D2D1_STROKE_STYLE_PROPERTIES1 {
                startCap: D2D1_CAP_STYLE_FLAT,
                endCap: D2D1_CAP_STYLE_FLAT,
                dashCap: D2D1_CAP_STYLE_FLAT,
                ..Default::default()
            };
            let flat_cap_stroke_style: ID2D1StrokeStyle =
                d2d_factory.CreateStrokeStyle(&stroke_props, None)?.into();

            let sync_interval = if enable_vsync {
                debug!("VSync enabled (sync_interval = 1)");
                1
            } else {
                debug!("VSync disabled (sync_interval = 0) for maximum frame rate");
                0
            };

            Ok(Self {
                d3d_device,
                d3d_context,
                d2d_factory,
                d2d_device,
                d2d_context,
                d2d_bitmap,
                intermediate_bitmap: None,
                swap_chain_texture,
                intermediate_texture: None,
                dwrite_factory,
                swap_chain,
                composition_device,
                _composition_target: composition_target,
                _composition_visual: composition_visual,
                brush_cache: RefCell::new(HashMap::new()),
                flat_cap_stroke_style,
                sync_interval,
                frame_latency_waitable,
                dirty_rect_enabled,
                current_frame_dirty: Cell::new(DirtyRegion::Empty),
                // Both buffers start stale: force a full copy until each has been primed.
                pending_dirty: RefCell::new([DirtyRegion::Full; SWAP_BUFFER_COUNT]),
                write_index: Cell::new(0),
                width,
                height,
            })
        }
    }

    /// Get the Direct2D device context for drawing
    pub fn context(&self) -> &ID2D1DeviceContext {
        &self.d2d_context
    }

    /// Get the DirectWrite factory for text rendering
    pub fn dwrite_factory(&self) -> &IDWriteFactory {
        &self.dwrite_factory
    }

    /// Get current render target dimensions
    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Begin a rendering frame
    pub fn begin_draw(&self) {
        // Block until the swap chain is ready for a new frame. This paces frame production to the
        // present pipeline (max latency 1), so we never render frames the compositor will discard.
        const FRAME_WAIT_TIMEOUT_MS: u32 = 1000;
        unsafe {
            WaitForSingleObjectEx(
                self.frame_latency_waitable,
                FRAME_WAIT_TIMEOUT_MS,
                BOOL::from(false),
            );

            self.current_frame_dirty.set(DirtyRegion::Empty);

            self.d2d_context.BeginDraw();
            // Disable antialiasing for pixel-perfect rendering
            self.d2d_context
                .SetAntialiasMode(D2D1_ANTIALIAS_MODE_ALIASED);
            // Reset to normal blend mode (in case it was changed for erasure)
            self.d2d_context
                .SetPrimitiveBlend(D2D1_PRIMITIVE_BLEND_SOURCE_OVER);
        }
    }

    /// Expand the current frame's dirty region by a pixel rectangle.
    fn mark_dirty(&self, region: DirtyRegion) {
        self.current_frame_dirty
            .set(self.current_frame_dirty.get().union(region));
    }

    /// Expand the current frame's dirty region to cover a stroked/filled primitive.
    fn mark_dirty_bounds(&self, l: f32, t: f32, r: f32, b: f32, thickness: f32) {
        let margin = thickness * 0.5 + 1.0;
        self.mark_dirty(DirtyRegion::Rect {
            l: l.min(r) - margin,
            t: t.min(b) - margin,
            r: l.max(r) + margin,
            b: t.max(b) + margin,
        });
    }

    /// Clear the render target with a color
    pub fn clear(&self, color: D2D1_COLOR_F) {
        self.mark_dirty(DirtyRegion::Full);
        unsafe {
            self.d2d_context.Clear(Some(&color));
        }
    }

    pub fn is_incremental(&self) -> bool {
        self.intermediate_bitmap.is_some()
    }

    pub fn incremental(&mut self) -> Result<()> {
        self.incremental_with_copy(true)
    }

    /// Enable incremental rendering mode without copying existing content
    ///
    /// Incremental rendering uses an intermediate bitmap as the render target,
    /// which accumulates drawing operations across frames. This is CRITICAL for performance:
    /// - Without incremental: Full scene redraw every frame (~20% GPU usage)
    /// - With incremental: Only draw new content each frame (~1% GPU usage)
    ///
    /// The intermediate bitmap is copied to the swap chain during end_draw() for presentation.
    /// Uses NEAREST_NEIGHBOR interpolation for efficient 1:1 pixel-aligned copy.
    pub fn incremental_no_copy(&mut self) -> Result<()> {
        self.incremental_with_copy(false)
    }

    fn incremental_with_copy(&mut self, copy_existing: bool) -> Result<()> {
        if self.is_incremental() {
            return Ok(());
        }

        let intermediate_bitmap_properties = D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.0,
            dpiY: 96.0,
            bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET,
            colorContext: ManuallyDrop::new(None),
        };

        let intermediate_bitmap: ID2D1Bitmap1 = unsafe {
            self.d2d_context
                .CreateBitmap(
                    D2D_SIZE_U {
                        width: self.width,
                        height: self.height,
                    },
                    None,
                    0,
                    &intermediate_bitmap_properties,
                )
                .context("Failed to create intermediate bitmap")?
        };

        // Copy current swap chain content to intermediate bitmap if requested
        // Only copy if there's existing content to preserve (e.g., after reverse animation)
        if copy_existing {
            unsafe {
                let src_rect = windows::Win32::Graphics::Direct2D::Common::D2D_RECT_U {
                    left: 0,
                    top: 0,
                    right: self.width,
                    bottom: self.height,
                };
                let dest_point =
                    windows::Win32::Graphics::Direct2D::Common::D2D_POINT_2U { x: 0, y: 0 };

                intermediate_bitmap
                    .CopyFromBitmap(Some(&dest_point), &self.d2d_bitmap, Some(&src_rect))
                    .context("Failed to copy swap chain content to intermediate bitmap")?;
            }
        }

        // Switch render target to intermediate bitmap
        unsafe {
            self.d2d_context.SetTarget(&intermediate_bitmap);
        }

        // Extract underlying D3D11 texture for efficient GPU-level copying
        let intermediate_texture: ID3D11Texture2D = unsafe {
            intermediate_bitmap
                .GetSurface()
                .context("Failed to get surface from intermediate bitmap")?
                .cast::<ID3D11Texture2D>()
                .context("Failed to cast surface to ID3D11Texture2D")?
        };

        self.intermediate_bitmap = Some(intermediate_bitmap);
        self.intermediate_texture = Some(intermediate_texture);

        Ok(())
    }

    pub fn non_incremental(&mut self) {
        if !self.is_incremental() {
            return;
        }

        // Clear intermediate bitmap and switch back to swap chain bitmap
        unsafe {
            self.d2d_context.SetTarget(&self.d2d_bitmap);
        }
        self.intermediate_bitmap = None;
        self.intermediate_texture = None;
    }

    /// Copy the whole intermediate bitmap to the swap chain back buffer.
    fn copy_full(&self) {
        unsafe {
            self.d3d_context.CopyResource(
                &self.swap_chain_texture,
                self.intermediate_texture.as_ref().unwrap(),
            );
        }
    }

    /// Clamp a dirty region to the render target and convert to an integer rectangle.
    /// Returns None when the whole buffer should be refreshed (full region, empty, or degenerate).
    fn clamp_region(&self, region: DirtyRegion) -> Option<RECT> {
        let DirtyRegion::Rect { l, t, r, b } = region else {
            return None;
        };
        let left = l.max(0.0).floor() as i32;
        let top = t.max(0.0).floor() as i32;
        let right = r.min(self.width as f32).ceil() as i32;
        let bottom = b.min(self.height as f32).ceil() as i32;
        if right <= left || bottom <= top {
            return None;
        }
        Some(RECT {
            left,
            top,
            right,
            bottom,
        })
    }

    /// Present the whole frame to screen.
    fn present_full(&self) -> Result<()> {
        let present_hr = unsafe { self.swap_chain.Present(self.sync_interval, DXGI_PRESENT(0)) };
        self.finish_present(present_hr)
    }

    /// Present only the given changed rectangles to screen.
    fn present_dirty(&self, rects: &[RECT]) -> Result<()> {
        let params = DXGI_PRESENT_PARAMETERS {
            DirtyRectsCount: rects.len() as u32,
            pDirtyRects: rects.as_ptr() as *mut RECT,
            pScrollRect: std::ptr::null_mut(),
            pScrollOffset: std::ptr::null_mut::<POINT>(),
        };
        let present_hr =
            unsafe { self.swap_chain.Present1(self.sync_interval, DXGI_PRESENT(0), &params) };
        self.finish_present(present_hr)
    }

    /// Handle present result (device-loss errors) and commit the composition.
    fn finish_present(&self, present_hr: HRESULT) -> Result<()> {
        if present_hr.is_err() {
            if present_hr == DXGI_ERROR_DEVICE_REMOVED {
                let device_removed_reason = unsafe { self.d3d_device.GetDeviceRemovedReason() };
                anyhow::bail!(
                    "GPU device removed during Present (DXGI_ERROR_DEVICE_REMOVED). \
                     Reason: {:?}. This typically indicates a GPU driver crash or hardware issue.",
                    device_removed_reason
                );
            } else if present_hr == DXGI_ERROR_DEVICE_RESET {
                anyhow::bail!(
                    "GPU device reset during Present (DXGI_ERROR_DEVICE_RESET). \
                     Device needs to be recreated."
                );
            } else {
                present_hr.ok().context("Present failed")?;
            }
        }

        unsafe {
            self.composition_device
                .Commit()
                .context("DirectComposition Commit failed")?;
        }
        Ok(())
    }

    /// End a rendering frame and present to screen
    pub fn end_draw(&self) -> Result<()> {
        // Finish drawing to intermediate bitmap
        unsafe {
            self.d2d_context
                .EndDraw(None, None)
                .context("Direct2D EndDraw failed")?;
        }

        // Direct-to-swap-chain rendering: nothing to copy, present the whole frame.
        if !self.is_incremental() {
            return self.present_full();
        }

        // Flush D2D commands to ensure all rendering is complete before the D3D11 copy.
        unsafe {
            let _ = self.d2d_context.Flush(None, None);
        }

        let current = self.current_frame_dirty.get();

        // Escape hatch: copy and present the whole frame (use if partial updates show artifacts).
        if !self.dirty_rect_enabled {
            self.copy_full();
            return self.present_full();
        }

        // This frame's changes make every buffer stale. Refresh the back buffer we are about to
        // present (write_index) by the full region it has accumulated, then mark it up to date.
        let idx = self.write_index.get();
        let region = {
            let mut pending = self.pending_dirty.borrow_mut();
            for slot in pending.iter_mut() {
                *slot = slot.union(current);
            }
            let region = pending[idx];
            pending[idx] = DirtyRegion::Empty;
            region
        };
        self.write_index.set((idx + 1) % SWAP_BUFFER_COUNT);

        match self.clamp_region(region) {
            None => {
                self.copy_full();
                self.present_full()
            }
            Some(rect) => {
                unsafe {
                    let src_box = D3D11_BOX {
                        left: rect.left as u32,
                        top: rect.top as u32,
                        front: 0,
                        right: rect.right as u32,
                        bottom: rect.bottom as u32,
                        back: 1,
                    };
                    self.d3d_context.CopySubresourceRegion(
                        &self.swap_chain_texture,
                        0,
                        rect.left as u32,
                        rect.top as u32,
                        0,
                        self.intermediate_texture.as_ref().unwrap(),
                        0,
                        Some(&src_box as *const D3D11_BOX),
                    );
                }
                self.present_dirty(&[rect])
            }
        }
    }

    /// Create a command list from operations (for caching/replay)
    /// This must be called OUTSIDE of a BeginDraw/EndDraw pair
    pub fn create_command_list(&self, operations: &[DrawOperation]) -> Result<ID2D1CommandList> {
        use windows::Win32::Graphics::Direct2D::ID2D1CommandList;

        unsafe {
            // Create command list
            let command_list: ID2D1CommandList = self.d2d_context.CreateCommandList()?;

            // Set command list as target
            let old_target = self.d2d_context.GetTarget()?;
            self.d2d_context.SetTarget(&command_list);

            // Record drawing operations
            self.d2d_context.BeginDraw();
            self.draw_batch(operations)?;
            self.d2d_context.EndDraw(None, None)?;

            // Close command list
            command_list.Close()?;

            // Restore original target
            self.d2d_context.SetTarget(&old_target);

            Ok(command_list)
        }
    }

    /// Draw a command list
    pub fn draw_command_list(&self, command_list: &ID2D1CommandList) -> Result<()> {
        unsafe {
            self.d2d_context.DrawImage(
                command_list,
                None,
                None,
                Default::default(),
                Default::default(),
            );
        }
        Ok(())
    }

    /// Set blend mode to MIN for pixel-perfect erasure
    /// MIN mode: O = Min(S + 1-SA, D), so drawing black (0,0,0) always results in black
    /// This handles partial pixel coverage correctly unlike COPY mode
    pub fn set_min_blend(&self) {
        unsafe {
            self.d2d_context.SetPrimitiveBlend(D2D1_PRIMITIVE_BLEND_MIN);
        }
    }

    /// Restore normal blend mode
    pub fn set_normal_blend(&self) {
        unsafe {
            self.d2d_context
                .SetPrimitiveBlend(D2D1_PRIMITIVE_BLEND_SOURCE_OVER);
        }
    }

    /// Draw a line between two points
    pub fn draw_line(
        &self,
        start: Vector2,
        end: Vector2,
        color: &D2D1_COLOR_F,
        thickness: f32,
    ) -> Result<()> {
        self.mark_dirty_bounds(start.X, start.Y, end.X, end.Y, thickness);
        let brush = self.get_solid_brush(color)?;
        unsafe {
            self.d2d_context
                .DrawLine(start, end, &brush, thickness, &self.flat_cap_stroke_style);
        }
        Ok(())
    }

    pub fn draw_rect(&self, rect: &D2D_RECT_F, color: &D2D1_COLOR_F, thickness: f32) -> Result<()> {
        self.mark_dirty_bounds(rect.left, rect.top, rect.right, rect.bottom, thickness);
        let brush = self.get_solid_brush(color)?;
        unsafe {
            self.d2d_context
                .DrawRectangle(rect, &brush, thickness, None);
        }
        Ok(())
    }

    pub fn draw_filled_rect(&self, rect: &D2D_RECT_F, color: &D2D1_COLOR_F) -> Result<()> {
        self.mark_dirty_bounds(rect.left, rect.top, rect.right, rect.bottom, 0.0);
        let brush = self.get_solid_brush(color)?;
        unsafe {
            self.d2d_context.FillRectangle(rect, &brush);
        }
        Ok(())
    }

    pub fn draw_polyline(
        &self,
        points: &[Vector2],
        color: &D2D1_COLOR_F,
        thickness: f32,
    ) -> Result<()> {
        self.mark_dirty(op_dirty_region(&DrawOperation::Polyline {
            points: points.to_vec(),
            color: *color,
            thickness,
        }));
        let brush = self.get_solid_brush(color)?;

        // Create path geometry for the polyline
        let path_geometry = unsafe {
            self.d2d_factory
                .CreatePathGeometry()
                .context("Failed to create path geometery")?
        };

        let geometry_sink = unsafe {
            path_geometry
                .Open()
                .context("Failed to open geometry sink")?
        };

        unsafe {
            geometry_sink.AddLines(points);
        }

        unsafe {
            geometry_sink
                .Close()
                .context("Failed to close path geometry")?;
        }

        unsafe {
            self.d2d_context.DrawGeometry(
                &path_geometry,
                &brush,
                thickness,
                &self.flat_cap_stroke_style,
            );
        }
        Ok(())
    }

    /// Draw multiple operations in a batch using immediate-mode drawing (no geometry groups)
    ///
    /// Geometry groups add massive overhead from CreatePathGeometry/CreateRectangleGeometry
    /// COM object creation every frame. For immediate-mode rendering, direct drawing is 10x faster.
    pub fn draw_batch(&self, operations: &[DrawOperation]) -> Result<()> {
        if operations.is_empty() {
            return Ok(());
        }

        for op in operations {
            self.mark_dirty(op_dirty_region(op));
        }

        // Group operations by color and type to minimize brush switches
        use std::collections::HashMap;
        #[derive(Hash, Eq, PartialEq)]
        struct DrawKey {
            color_key: u32,
            is_fill: bool,
            thickness_bits: u32,
        }

        let mut grouped: HashMap<DrawKey, Vec<&DrawOperation>> = HashMap::new();

        for op in operations {
            let (color_key, is_fill, thickness) = match op {
                DrawOperation::Line {
                    color, thickness, ..
                } => (Self::color_to_key(color), false, *thickness),
                DrawOperation::Rect {
                    color, thickness, ..
                } => (Self::color_to_key(color), false, *thickness),
                DrawOperation::FilledRect { color, .. } => (Self::color_to_key(color), true, 0.0),
                DrawOperation::Polyline {
                    color, thickness, ..
                } => (Self::color_to_key(color), false, *thickness),
            };

            let key = DrawKey {
                color_key,
                is_fill,
                thickness_bits: thickness.to_bits(),
            };
            grouped.entry(key).or_default().push(op);
        }

        // Process each color/type group - use direct drawing (no geometry creation overhead)
        for (key, ops) in grouped {
            let color = Self::key_to_color(key.color_key);
            let brush = self.get_solid_brush(&color)?;

            unsafe {
                if key.is_fill {
                    // Draw filled rectangles directly
                    for op in ops {
                        if let DrawOperation::FilledRect { rect, .. } = op {
                            self.d2d_context.FillRectangle(rect, &brush);
                        }
                    }
                } else {
                    // Draw stroked shapes directly
                    let thickness = f32::from_bits(key.thickness_bits);
                    for op in ops {
                        match op {
                            DrawOperation::Line { start, end, .. } => {
                                self.d2d_context.DrawLine(
                                    *start,
                                    *end,
                                    &brush,
                                    thickness,
                                    &self.flat_cap_stroke_style,
                                );
                            }
                            DrawOperation::Rect { rect, .. } => {
                                self.d2d_context.DrawRectangle(
                                    rect,
                                    &brush,
                                    thickness,
                                    &self.flat_cap_stroke_style,
                                );
                            }
                            DrawOperation::Polyline { points, .. } => {
                                // For polylines, we need a geometry (but don't group it)
                                if points.len() >= 2 {
                                    let path = self.d2d_factory.CreatePathGeometry()?;
                                    let sink = path.Open()?;
                                    sink.BeginFigure(points[0], D2D1_FIGURE_BEGIN_HOLLOW);
                                    sink.AddLines(&points[1..]);
                                    sink.EndFigure(D2D1_FIGURE_END_OPEN);
                                    sink.Close()?;

                                    self.d2d_context.DrawGeometry(
                                        &path,
                                        &brush,
                                        thickness,
                                        &self.flat_cap_stroke_style,
                                    );
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
        }

        Ok(())
    }

    /// Convert a cache key back to a color
    fn key_to_color(key: u32) -> D2D1_COLOR_F {
        let a = ((key >> 24) & 0xFF) as f32 / 255.0;
        let r = ((key >> 16) & 0xFF) as f32 / 255.0;
        let g = ((key >> 8) & 0xFF) as f32 / 255.0;
        let b = (key & 0xFF) as f32 / 255.0;
        D2D1_COLOR_F { r, g, b, a }
    }

    /// Create a solid color brush
    fn create_solid_brush(&self, color: &D2D1_COLOR_F) -> Result<ID2D1SolidColorBrush> {
        unsafe {
            self.d2d_context
                .CreateSolidColorBrush(color, None)
                .context("Failed to create solid color brush")
        }
    }

    /// Convert a color to a cache key (ARGB as u32)
    fn color_to_key(color: &D2D1_COLOR_F) -> u32 {
        let r = (color.r * 255.0).clamp(0.0, 255.0) as u32;
        let g = (color.g * 255.0).clamp(0.0, 255.0) as u32;
        let b = (color.b * 255.0).clamp(0.0, 255.0) as u32;
        let a = (color.a * 255.0).clamp(0.0, 255.0) as u32;
        (a << 24) | (r << 16) | (g << 8) | b
    }

    /// Get or create a cached brush for the given color
    pub fn get_solid_brush(&self, color: &D2D1_COLOR_F) -> Result<ID2D1SolidColorBrush> {
        let key = Self::color_to_key(color);

        // Check if brush exists in cache
        if let Some(brush) = self.brush_cache.borrow().get(&key) {
            return Ok(brush.clone());
        }

        // Create new brush and cache it
        let brush = self.create_solid_brush(color)?;
        self.brush_cache.borrow_mut().insert(key, brush.clone());

        Ok(brush)
    }

    /// Create a text format for rendering text
    pub fn create_text_format(
        &self,
        font_family: &str,
        font_size: f32,
    ) -> Result<IDWriteTextFormat> {
        unsafe {
            let font_family_wide: Vec<u16> = font_family
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();

            let text_format: IDWriteTextFormat = self
                .dwrite_factory
                .CreateTextFormat(
                    windows::core::PCWSTR::from_raw(font_family_wide.as_ptr()),
                    None,
                    DWRITE_FONT_WEIGHT_NORMAL,
                    DWRITE_FONT_STYLE_NORMAL,
                    DWRITE_FONT_STRETCH_NORMAL,
                    font_size,
                    w!("en-us"),
                )
                .context("Failed to create text format")?;

            let _ = text_format.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER);
            let _ = text_format.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);

            Ok(text_format)
        }
    }

    /// Phase 3: Create a command list from operations for efficient replay
    pub fn create_command_list_from_operations(
        &self,
        operations: &[DrawOperation],
    ) -> Result<ID2D1CommandList> {
        unsafe {
            // Create command list
            let command_list: ID2D1CommandList = self
                .d2d_context
                .CreateCommandList()
                .context("Failed to create command list")?;

            // Set command list as render target
            let previous_target = self.d2d_context.GetTarget().ok();
            self.d2d_context.SetTarget(&command_list);

            // Begin recording
            self.d2d_context.BeginDraw();

            // Draw all operations
            self.draw_batch(operations)?;

            // End recording
            self.d2d_context
                .EndDraw(None, None)
                .context("Failed to end draw on command list")?;

            // Close command list
            command_list
                .Close()
                .context("Failed to close command list")?;

            // Restore previous render target
            if let Some(target) = previous_target {
                self.d2d_context.SetTarget(&target);
            }

            Ok(command_list)
        }
    }
}
