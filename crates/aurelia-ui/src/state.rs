use aurelia_core::blend::BlendMode;
use aurelia_core::brush::BrushSettings;
use aurelia_core::clipboard::ClipboardImage;
use aurelia_core::color::{Color, DEFAULT_PALETTE};
use aurelia_core::document::{Document, EditorState, GuideLine, StraightRulerState};
use aurelia_core::history::HistoryStack;
use aurelia_core::layer::{Layer, LayerBuffer, PixelFormat};
use aurelia_core::selection::{SelectionCombineMode, SelectionMask, StrokePosition};
use aurelia_core::symmetry::SymmetryConfig;
use aurelia_core::transform::{
    AffineTransform2D, InterpolationMode, MeshWarpGrid, PerspectiveQuadTransform, RenderMode,
    ThinPlateSpline2D, TransformMode, TransformPatch,
};
use glam::Vec2;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// One committed selection change, retained so Ctrl+Z can restore the previous mask (#36).
#[derive(Debug, Clone)]
pub struct SelectionEdit {
    pub before: Option<SelectionMask>,
    pub after: Option<SelectionMask>,
}

/// One open document and everything whose lifetime is tied to it.
///
/// Phase 1 of the multi-document work keeps exactly one session on `AppState`, so behaviour is
/// unchanged; the type exists so the tab work can turn the field into a `Vec` without moving
/// document-bound state out of it again. Undo history, viewport pan/zoom, the on-disk path and
/// the dirty bookkeeping all belong to the session, not to the application.
pub struct DocumentSession {
    pub document: Document,
    pub history: HistoryStack,
    pub pan: Vec2,
    pub zoom: f32,
    pub document_path: Option<PathBuf>,
    pub saved_generation: u64,
    pub autosave_pending: bool,
    pub editor_dirty: bool,
}

impl std::fmt::Debug for DocumentSession {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DocumentSession")
            .field("path", &self.document_path)
            .field("size", &(self.document.width, self.document.height))
            .field("generation", &self.history.generation())
            .field(
                "dirty",
                &(self.history.generation() != self.saved_generation || self.editor_dirty),
            )
            .finish()
    }
}

impl DocumentSession {
    pub fn new(document: Document) -> Self {
        Self {
            document,
            history: HistoryStack::new(50),
            pan: Vec2::ZERO,
            zoom: 1.0,
            document_path: None,
            saved_generation: 0,
            autosave_pending: false,
            editor_dirty: false,
        }
    }
}

#[cfg(test)]
/// Serialises tests that set the process-global style-library path override.
pub(crate) static STYLE_LIBRARY_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
/// Serialises tests that set the process-global autosave-directory override.
pub(crate) static AUTOSAVE_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
/// A writable test directory under the crate target folder. OS temp can be ACL-locked.
pub(crate) fn test_dir(tag: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("target")
        .join("test-tmp")
        .join(tag);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("test directory");
    dir
}

#[cfg(test)]
thread_local! {
    static TEST_AUTOSAVE_DIR: std::cell::RefCell<Option<std::path::PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn set_test_autosave_dir(dir: Option<std::path::PathBuf>) {
    TEST_AUTOSAVE_DIR.with(|slot| *slot.borrow_mut() = dir);
}

/// One in-progress coalesced property edit (rename, opacity drag, adjustment sliders), so a
/// whole gesture becomes a single undo step.
#[derive(Debug, Clone)]
pub struct PropertyEditSession {
    pub layer_id: u64,
    pub description: &'static str,
    pub before: aurelia_core::history::LayerPropertiesSnapshot,
}
/// One in-progress layer-style edit gesture, so dragging a slider produces one undo step.
#[derive(Debug, Clone)]
pub struct StyleEditSession {
    pub layer_id: u64,
    pub before: aurelia_core::layer_style::LayerStyles,
}

/// One text gesture (typing, font/size changes, move or resize): the pixels and the editable
/// configuration at the start, so undo restores both.
#[derive(Debug, Clone)]
pub struct TextEditSession {
    pub layer_id: u64,
    pub pixels_before: Vec<u8>,
    pub text_before: Option<aurelia_core::layer::TextLayerConfig>,
}

/// Human label for a storage format, used in copy/paste status messages.
fn format_label(format: PixelFormat) -> &'static str {
    match format {
        PixelFormat::Srgb8 => "RGBA8",
        PixelFormat::Srgb16 => "RGBA16",
    }
}

/// Clears pixels through the selection (or the whole layer when there is none).
///
/// Coverage scales the remaining alpha, so a Cut through a feathered selection leaves a soft
/// hole rather than a hard rectangle; the same rule Copy uses for the payload.
fn clear_region<C: aurelia_core::pixel::Channel>(
    pixels: &mut [C],
    layer_w: u32,
    layer_h: u32,
    offset_x: i32,
    offset_y: i32,
    selection: Option<&SelectionMask>,
) {
    for ly in 0..layer_h {
        for lx in 0..layer_w {
            let canvas_x = lx as i32 + offset_x;
            let canvas_y = ly as i32 + offset_y;
            let coverage = selection
                .map(|mask| {
                    if canvas_x < 0 || canvas_y < 0 {
                        0
                    } else {
                        mask.get_value(canvas_x as u32, canvas_y as u32) as u32
                    }
                })
                .unwrap_or(255);
            if coverage == 0 {
                continue;
            }
            let index = ((ly as usize) * (layer_w as usize) + lx as usize) * 4;
            if index + 3 >= pixels.len() {
                continue;
            }
            let alpha = pixels[index + 3].to_scaled_f32();
            let kept = alpha * (255 - coverage) as f32 / 255.0;
            pixels[index + 3] = C::from_scaled_f32(kept);
        }
    }
}

fn clear_region_8(
    pixels: &mut [u8],
    layer_w: u32,
    layer_h: u32,
    offset_x: i32,
    offset_y: i32,
    selection: Option<&SelectionMask>,
) {
    clear_region(pixels, layer_w, layer_h, offset_x, offset_y, selection);
}

fn clear_region_16(
    pixels: &mut [u16],
    layer_w: u32,
    layer_h: u32,
    offset_x: i32,
    offset_y: i32,
    selection: Option<&SelectionMask>,
) {
    clear_region(pixels, layer_w, layer_h, offset_x, offset_y, selection);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransformHandle {
    // Affine Box Handles
    TopLeft,
    TopCenter,
    TopRight,
    MidRight,
    BottomRight,
    BottomCenter,
    BottomLeft,
    MidLeft,
    RotateStem,
    Pivot,
    BodyTranslate,

    // Perspective Quad Handles
    QuadCorner(usize), // 0: TopLeft, 1: TopRight, 2: BottomRight, 3: BottomLeft

    // Mesh Grid Handles
    MeshVertex(usize), // Vertex index in mesh_grid.vertices

    // Thin Plate Spline Landmark Handles
    TpsPin(usize), // Pin index in tps_target_pins
}

#[derive(Debug, Clone)]
pub struct TransformSession {
    pub is_active: bool,
    pub mode: TransformMode,
    pub original_layer_pixels: Vec<u8>,
    pub extracted_patch: TransformPatch,
    pub patch_w: u32,
    pub patch_h: u32,
    pub patch_origin: Vec2,
    pub transform: AffineTransform2D,
    pub quad: PerspectiveQuadTransform,
    pub mesh_grid: MeshWarpGrid,
    pub tps: ThinPlateSpline2D,
    pub tps_source_pins: Vec<Vec2>,
    pub tps_target_pins: Vec<Vec2>,
    pub interpolation: InterpolationMode,
    pub active_handle: Option<TransformHandle>,
    pub drag_start_canvas_pos: Vec2,
    pub initial_transform: AffineTransform2D,
    pub lock_aspect: bool,
    pub grid_rows: usize,
    pub grid_cols: usize,
}

impl Default for TransformSession {
    fn default() -> Self {
        Self {
            is_active: false,
            mode: TransformMode::Affine,
            original_layer_pixels: Vec::new(),
            extracted_patch: TransformPatch::Srgb8(Vec::new()),
            patch_w: 0,
            patch_h: 0,
            patch_origin: Vec2::ZERO,
            transform: AffineTransform2D::default(),
            quad: PerspectiveQuadTransform::default(),
            mesh_grid: MeshWarpGrid::new(4, 4, Vec2::ZERO, 100.0, 100.0),
            tps: ThinPlateSpline2D::default(),
            tps_source_pins: Vec::new(),
            tps_target_pins: Vec::new(),
            interpolation: InterpolationMode::Bicubic,
            active_handle: None,
            drag_start_canvas_pos: Vec2::ZERO,
            initial_transform: AffineTransform2D::default(),
            lock_aspect: false,
            grid_rows: 4,
            grid_cols: 4,
        }
    }
}

/// Whether a layer has a non-zero alpha channel at a canvas coordinate.
///
/// The transform session bounds its source rectangle by content alpha. Reading the native
/// buffer keeps that scan working at both storage widths; the patch extraction and rendering
/// that follow are what carry the pixels themselves.
fn layer_has_alpha(layer: &Layer, x: u32, y: u32) -> bool {
    let Some(index) = layer.pixel_index(x, y) else {
        return false;
    };
    match layer.buffer() {
        LayerBuffer::Srgb8(bytes) => bytes.get(index + 3).is_some_and(|&alpha| alpha > 0),
        LayerBuffer::Srgb16(channels) => channels.get(index + 3).is_some_and(|&alpha| alpha > 0),
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CanvasPreset {
    pub category: &'static str,
    pub name: &'static str,
    pub width: u32,
    pub height: u32,
}

impl CanvasPreset {
    pub const ALL: &'static [Self] = &[
        // Digital Art
        Self {
            category: "Digital Art",
            name: "1:1 Square (1024 × 1024)",
            width: 1024,
            height: 1024,
        },
        Self {
            category: "Digital Art",
            name: "2K Square (2048 × 2048)",
            width: 2048,
            height: 2048,
        },
        Self {
            category: "Digital Art",
            name: "4K Master (4096 × 4096)",
            width: 4096,
            height: 4096,
        },
        // Screen & Display
        Self {
            category: "Screen & Video",
            name: "1080p FHD (1920 × 1080)",
            width: 1920,
            height: 1080,
        },
        Self {
            category: "Screen & Video",
            name: "1440p QHD (2560 × 1440)",
            width: 2560,
            height: 1440,
        },
        Self {
            category: "Screen & Video",
            name: "4K UHD (3840 × 2160)",
            width: 3840,
            height: 2160,
        },
        Self {
            category: "Screen & Video",
            name: "Ultrawide (3440 × 1440)",
            width: 3440,
            height: 1440,
        },
        // Social Media
        Self {
            category: "Social Media",
            name: "Twitter / X Banner (1500 × 500)",
            width: 1500,
            height: 500,
        },
        Self {
            category: "Social Media",
            name: "YouTube Thumb (1280 × 720)",
            width: 1280,
            height: 720,
        },
        Self {
            category: "Social Media",
            name: "Mobile Story (1080 × 1920)",
            width: 1080,
            height: 1920,
        },
        Self {
            category: "Social Media",
            name: "Instagram Portrait (1080 × 1350)",
            width: 1080,
            height: 1350,
        },
        // Print Documents
        Self {
            category: "Print",
            name: "A4 @ 300 DPI (2480 × 3508)",
            width: 2480,
            height: 3508,
        },
        Self {
            category: "Print",
            name: "A5 @ 300 DPI (1748 × 2480)",
            width: 1748,
            height: 2480,
        },
        Self {
            category: "Print",
            name: "Photo 4×6 (1200 × 1800)",
            width: 1200,
            height: 1800,
        },
        // Pixel Art
        Self {
            category: "Pixel Art",
            name: "Sprite (32 × 32)",
            width: 32,
            height: 32,
        },
        Self {
            category: "Pixel Art",
            name: "Icon (64 × 64)",
            width: 64,
            height: 64,
        },
        Self {
            category: "Pixel Art",
            name: "Scene (128 × 128)",
            width: 128,
            height: 128,
        },
        Self {
            category: "Pixel Art",
            name: "Retro (256 × 256)",
            width: 256,
            height: 256,
        },
    ];
}

/// Clipboard commands requested from the Edit menu. The host window performs them because
/// only it owns the Win32 clipboard; the state methods handle the internal payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingEditAction {
    Copy,
    Cut,
    Paste,
    CopyMerged,
}

/// One installed font the host discovered, ready for the text tool's font list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemFontEntry {
    pub family: String,
    pub path: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingFileAction {
    SaveProject,
    SaveProjectAs,
    OpenProject,
    ExportPng,
    OpenReferenceImage,
    AttachIccProfile,
    ConvertToIccProfile,
    LoadProofProfile,
    ImportBrush,
    ImportPresets,
    ExportPresets,
    LoadCustomFont,
    ImportStylePresets,
    ExportStylePresets,
    /// Load the installed font at this index of [`AppState::system_fonts`].
    LoadSystemFont(usize),
    NewCanvas(NewCanvasSpec),
}

/// Everything the New Canvas dialog collects, carried as one value so the variant does not
/// grow another positional argument every time a control is added.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NewCanvasSpec {
    pub width: u32,
    pub height: u32,
    /// 0: dark, 1: white, 2: transparent
    pub bg_mode: u8,
    pub format: PixelFormat,
}

/// Inclusive bounds for the values the Preferences dialog accepts.
pub const AUTOSAVE_INTERVAL_RANGE: (u64, u64) = (15, 3600);
pub const UNDO_BUDGET_MB_RANGE: (u32, u32) = (16, 4096);

/// A working copy of the persisted editor preferences.
///
/// The dialog edits this, validates it, and only then writes it back to [`AppState`], so a
/// cancelled or invalid edit cannot leave half-applied settings behind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PreferencesDraft {
    pub autosave_enabled: bool,
    pub autosave_interval_secs: u64,
    pub undo_budget_mb: u32,
    pub jpeg_quality: u8,
    pub theme: aurelia_core::color::ThemeMode,
    /// Opt-in experimental 10-bit presentation path.
    pub tenbit_enabled: bool,
}

impl Default for PreferencesDraft {
    fn default() -> Self {
        Self {
            autosave_enabled: true,
            autosave_interval_secs: 120,
            undo_budget_mb: (HistoryStack::DEFAULT_MAX_BYTES / (1024 * 1024)) as u32,
            jpeg_quality: 90,
            theme: aurelia_core::color::ThemeMode::Dawn,
            tenbit_enabled: false,
        }
    }
}

impl PreferencesDraft {
    pub fn from_state(state: &AppState) -> Self {
        Self {
            autosave_enabled: state.autosave_enabled,
            autosave_interval_secs: state.autosave_interval_secs,
            undo_budget_mb: state.undo_budget_mb,
            jpeg_quality: state.jpeg_quality,
            theme: state.session.document.theme,
            tenbit_enabled: state.tenbit_enabled,
        }
    }

    /// Rejects out-of-range values with a message naming the field and its accepted range.
    /// Every control already clamps, so this guards text entry, future controls and tests.
    pub fn validate(&self) -> Result<(), String> {
        let (min_interval, max_interval) = AUTOSAVE_INTERVAL_RANGE;
        if !(min_interval..=max_interval).contains(&self.autosave_interval_secs) {
            return Err(format!(
                "Autosave interval must be between {min_interval} and {max_interval} seconds."
            ));
        }
        let (min_budget, max_budget) = UNDO_BUDGET_MB_RANGE;
        if !(min_budget..=max_budget).contains(&self.undo_budget_mb) {
            return Err(format!(
                "Undo budget must be between {min_budget} and {max_budget} MiB."
            ));
        }
        if !(1..=100).contains(&self.jpeg_quality) {
            return Err("JPEG quality must be between 1 and 100.".to_string());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveFilterModal {
    None,
    Hsl,
    BrightnessContrast,
    ColorBalance,
    PosterizeThreshold,
    GaussianBlur,
    SharpenUnsharp,
    FilmGrain,
    VignetteChromatic,
    Levels,
    Colorize,
    Pixelate,
    MotionBlur,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReferenceMode {
    FloatingWindow, // Detached separate lightbox dock
    CanvasTracing,  // Pinned directly to canvas for tracing paper overlay/underlay
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowAction {
    Minimize,
    ToggleMaximize,
    Close,
}

/// A persisted measurement guide in canvas coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuideOrientation {
    Horizontal,
    Vertical,
}

/// What the Move tool acts on when the user starts a drag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MoveMode {
    /// Move only the active layer, even if another layer is under the cursor.
    SelectedLayer,
    /// Select and move the topmost visible layer under the cursor.
    FullMove,
}

/// A guide line currently being used as a snap target, for the overlay indicator.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SnapMarker {
    pub vertical: bool,
    pub position: f32,
}

/// A movable, rotatable straight-edge measurement ruler in canvas coordinates.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StraightRuler {
    pub origin: Vec2,
    pub angle_rad: f32,
    pub length: f32,
}

impl StraightRuler {
    /// Projects a canvas point onto the ruler's centerline, clamped to its endpoints.
    pub fn constrain(&self, point: Vec2) -> Vec2 {
        let dir = Vec2::new(self.angle_rad.cos(), self.angle_rad.sin());
        let along = (point - self.origin).dot(dir).clamp(0.0, self.length);
        self.origin + dir * along
    }

    /// Perpendicular distance from `point` to the ruler's infinite centerline.
    pub fn distance_to_line(&self, point: Vec2) -> f32 {
        let dir = Vec2::new(self.angle_rad.cos(), self.angle_rad.sin());
        let normal = Vec2::new(-dir.y, dir.x);
        (point - self.origin).dot(normal).abs()
    }

    /// True when `point` projects inside the ruler's span rather than past an endpoint.
    pub fn covers_projection(&self, point: Vec2) -> bool {
        let dir = Vec2::new(self.angle_rad.cos(), self.angle_rad.sin());
        let along = (point - self.origin).dot(dir);
        (0.0..=self.length).contains(&along)
    }

    /// Canvas points where the ruler's span crosses vertical or horizontal guide lines.
    ///
    /// Used to snap to an angled ruler/guide intersection exactly: two axis snaps can only
    /// meet at one point, and that point is usually not on the ruler.
    pub fn axis_intersections(&self, verticals: &[f32], horizontals: &[f32]) -> Vec<Vec2> {
        let mut points = Vec::new();
        let dir = Vec2::new(self.angle_rad.cos(), self.angle_rad.sin());
        if dir.x.abs() > 1e-6 {
            for &x in verticals {
                let t = (x - self.origin.x) / dir.x;
                if (0.0..=self.length).contains(&t) {
                    points.push(self.origin + dir * t);
                }
            }
        }
        if dir.y.abs() > 1e-6 {
            for &y in horizontals {
                let t = (y - self.origin.y) / dir.y;
                if (0.0..=self.length).contains(&t) {
                    points.push(self.origin + dir * t);
                }
            }
        }
        points
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Guide {
    pub orientation: GuideOrientation,
    /// Canvas-space coordinate: y for horizontal, x for vertical.
    pub position: f32,
}

pub struct AppState {
    /// The active document and its undo/viewport/dirty state.
    pub session: DocumentSession,
    /// Tab identity: the active session lives in `session`, inactive ones in `parked_tabs`.
    pub active_session_id: u64,
    pub next_session_id: u64,
    pub parked_tabs: Vec<ParkedTab>,
    /// Display order of tab ids, including the active tab.
    pub tab_order: Vec<u64>,
    /// Set by the tab strip; the host asks about unsaved changes before calling `close_tab`.
    pub pending_tab_close: Option<u64>,
    /// Set by the tab strip's context menu; the host prompts per dirty tab and closes.
    pub pending_close_scope: Option<CloseTabScope>,
    pub brush: BrushSettings,
    pub symmetry: SymmetryConfig,
    pub selection: Option<SelectionMask>,
    /// How the next selection region combines with the existing one (#36).
    pub selection_mode: SelectionCombineMode,
    /// Committed selection edits, newest last, so Ctrl+Z can restore the previous mask.
    pub selection_undo: Vec<SelectionEdit>,
    pub selection_redo: Vec<SelectionEdit>,
    /// True while the newest un-done action is a selection change; Ctrl+Z then targets it.
    pub selection_pending: bool,
    /// True while the newest undone action is a selection change; Ctrl+Y then replays it.
    pub selection_redo_pending: bool,
    /// Document history depth when the newest selection edit was committed. A document edit
    /// pushes past it; undoing back to it makes the selection edit the newest action again.
    pub selection_doc_depth: usize,
    pub color_slot_is_secondary: bool,
    pub color_history: Vec<Color>,
    pub status_message: String,
    pub cursor_canvas_pos: Vec2,
    pub show_help: bool,
    pub show_about_dialog: bool,
    pub show_ui_panels: bool, // Zen Mode / Full Canvas toggle
    pub show_gallery: bool,

    // ── Mask editing (#35) ──
    /// When true, freehand strokes edit the active layer's mask instead of its pixels.
    pub mask_editing: bool,
    /// Ruby overlay showing what the mask hides.
    pub mask_overlay: bool,
    /// Overlay texture, rebuilt only when the mask changes.
    pub mask_overlay_texture: Option<egui::TextureHandle>,
    pub mask_overlay_dirty: bool,

    // Overlay Toggles & Viewport
    pub show_grid: bool,
    pub grid_size: u32,
    pub grid_opacity: f32,
    /// Canvas-space origin of the grid. Dragging the on-canvas handle moves it.
    pub grid_origin: Vec2,
    /// Session-only horizontal/vertical measurement guides.
    pub guides: Vec<Guide>,
    pub guides_locked: bool,
    pub move_mode: MoveMode,
    pub snap_enabled: bool,
    pub snap_to_guides: bool,
    pub snap_to_layers: bool,
    /// Snap to the straight-edge ruler (any angle), including ruler/guide intersections.
    pub snap_to_ruler: bool,
    pub snap_markers: Vec<SnapMarker>,
    /// Canvas point the ruler snapped to this gesture, drawn as a crosshair.
    pub ruler_snap_marker: Option<Vec2>,
    pub straight_ruler: Option<StraightRuler>,
    /// Freehand strokes are projected onto the straight-edge ruler while enabled.
    pub ruler_draw: bool,
    pub show_rulers: bool,
    pub show_navigator: bool,
    /// Read-only undo/redo history section in the right dock (#38).
    pub show_history_panel: bool,
    pub flip_view_horizontal: bool,
    /// Chrome metrics written by the UI each frame, so canvas math follows the docks.
    pub left_panel_w: f32,
    pub right_panel_w: f32,
    /// Persisted side-panel width locks. Locked panels cannot be resized by dragging.
    pub left_panel_locked: bool,
    pub right_panel_locked: bool,
    pub header_h: f32,
    pub footer_h: f32,
    /// egui pixels-per-point for the current frame. Panel sizes above and all
    /// view geometry (`pan`, `zoom`, `viewport_*`) are in physical pixels; egui
    /// layout and painting are in points. Convert with this at the boundary.
    pub ui_ppp: f32,
    pub perspective: aurelia_core::perspective::PerspectiveConfig,
    pub show_perspective_dock: bool,
    pub active_adjustment_modal: Option<u64>,

    // New Canvas Modal
    pub show_new_canvas_dialog: bool,
    pub new_canvas_preset_idx: usize,
    pub new_canvas_w: u32,
    pub new_canvas_h: u32,
    pub new_canvas_lock_aspect: bool,
    pub new_canvas_aspect_ratio: f32,
    pub new_canvas_bg_mode: u8, // 0: Dark, 1: Pure White, 2: Transparent
    /// Storage format the next created document will use.
    pub new_canvas_format: PixelFormat,

    // Resize / Scale Modal
    pub show_resize_canvas_dialog: bool,
    pub resize_canvas_w: u32,
    pub resize_canvas_h: u32,
    pub resize_scale_mode: bool, // false: crop/extend, true: resample scale
    pub resize_bilinear: bool,
    /// Scale layer style radii/offsets with a resample (Photoshop's "Scale Styles").
    pub resize_scale_styles: bool,
    pub resize_anchor_center: bool,

    // Wand Tool Settings
    pub wand_tolerance: u8,
    pub wand_contiguous: bool,
    pub wand_sample_all_layers: bool,

    // Reference & Tracing System
    pub reference_mode: ReferenceMode,
    pub reference_image: Option<(u32, u32, Vec<u8>)>,
    pub ref_texture: Option<egui::TextureHandle>,
    pub show_ref_window: bool,
    pub ref_zoom: f32,
    pub ref_pan: Vec2,
    pub ref_backlight: bool,
    pub ref_backlight_mode: u8, // 0: Dark, 1: Lightbox Pure White, 2: Checkerboard

    // On-Canvas Tracing Paper Controls
    pub tracing_enabled: bool,
    pub tracing_opacity: f32,      // 0.05..=1.0
    pub tracing_pos: Vec2,         // Canvas coordinate offset (X, Y)
    pub tracing_scale: f32,        // Canvas scaling
    pub tracing_as_underlay: bool, // true: underlay (light table), false: ghost overlay (tracing sheet)
    pub tracing_locked: bool,

    // Painting state
    pub is_painting: bool,
    pub last_paint_pos: Option<Vec2>,
    pub stroke_pixels_backup: Option<Vec<u8>>,
    pub is_space_panning: bool,
    pub pan_drag_start: Option<Vec2>,
    /// Open coalesced property-edit transaction, if any.
    pub property_session: Option<PropertyEditSession>,
    pub pending_file_action: Option<PendingFileAction>,
    /// Installed fonts the host discovered at startup, sorted by family name. The text tool
    /// lists these; the host resolves the path when one is chosen.
    pub system_fonts: Vec<SystemFontEntry>,
    /// Project or PSD a menu asked to open. The host loads it after the frame, so the unsaved
    /// changes prompt and the load never run inside the egui frame.
    pub pending_open_path: Option<PathBuf>,
    /// Clipboard command requested by the Edit menu, processed by the host after the frame.
    pub pending_edit_action: Option<PendingEditAction>,

    // ── Document lifecycle & save safety ──
    pub recent_files: Vec<PathBuf>,
    pub autosave_enabled: bool,
    pub autosave_interval_secs: u64,
    pub last_autosave: Instant,
    /// Retained-memory ceiling for undo history, in MiB. Persisted with the other preferences.
    pub undo_budget_mb: u32,
    // ── Preferences dialog (#37) ──
    pub show_preferences_dialog: bool,
    pub preferences_draft: PreferencesDraft,
    pub preferences_error: Option<String>,
    /// Opt-in experimental 10-bit presentation. Off by default; requires a 10-bit output.
    pub tenbit_enabled: bool,
    // ── Discord Rich Presence ──
    /// Opt-in. Off by default; nothing is sent to Discord until enabled.
    pub discord_presence: bool,
    /// True when the binary was built with a Discord application id.
    pub discord_presence_configured: bool,
    /// Separate opt-in: include the project display name in the activity.
    pub discord_show_project_name: bool,
    // ── Clipboard (#v3.7.1) ──
    /// Internal clipboard: keeps the source storage width, so RGBA16 copies stay lossless.
    pub clipboard: Option<ClipboardImage>,
    /// Set when the internal clipboard should be mirrored to the Win32 clipboard by the host.
    pub clipboard_sync_pending: bool,
    /// Open style-edit gesture; see `begin_layer_style_edit`.
    pub style_edit: Option<StyleEditSession>,
    /// Open text-edit gesture (typing, style change, move or resize).
    pub text_edit: Option<TextEditSession>,
    pub show_discord_presence_dialog: bool,
    // ── Custom window chrome ──
    pub window_action: Option<WindowAction>,
    pub is_maximized: bool,
    // ── Export settings ──
    pub jpeg_quality: u8,
    pub sprite_columns: u32,
    /// Flat export format: 0 = PNG, 1 = JPEG, 2 = WebP.
    pub export_format: u8,
    pub drag_start_canvas_pos: Option<Vec2>,
    pub polygon_points: Vec<Vec2>,
    pub crop_box: Option<(Vec2, Vec2)>,

    // ── Filters & Adjustments State ──
    pub active_filter_modal: ActiveFilterModal,
    pub filter_original_pixels: Option<Vec<u8>>,
    pub filter_preview_active: bool,

    pub filter_hue_shift: f32,
    pub filter_saturation_scale: f32,
    pub filter_lightness_shift: f32,

    pub filter_brightness: f32,
    pub filter_contrast: f32,

    pub filter_cyan_red: f32,
    pub filter_magenta_green: f32,
    pub filter_yellow_blue: f32,

    pub filter_posterize_levels: u32,
    pub filter_threshold_val: u8,

    pub filter_blur_radius: f32,
    pub filter_sharpen_amount: f32,
    pub filter_unsharp_radius: f32,
    pub filter_unsharp_amount: f32,
    pub filter_unsharp_threshold: f32,

    pub filter_noise_intensity: f32,
    pub filter_noise_colored: bool,

    pub filter_vignette_radius: f32,
    pub filter_vignette_softness: f32,
    pub filter_vignette_darkness: f32,

    pub filter_chromatic_shift: f32,
    pub filter_chromatic_angle: f32,

    // ── Levels / Colorize / Pixelate / Motion Blur ──
    pub filter_levels_black: f32,
    pub filter_levels_white: f32,
    pub filter_levels_gamma: f32,
    pub filter_colorize_hue: f32,
    pub filter_colorize_saturation: f32,
    pub filter_pixelate_block: u32,
    pub filter_motion_distance: u32,
    pub filter_motion_angle: f32,

    // ── Free Transform Session ──
    pub transform_session: TransformSession,

    // ── Lasso & Selection Modifiers ──
    pub lasso_points: Vec<Vec2>,
    pub show_feather_dialog: bool,
    pub feather_radius: u32,
    pub show_expand_dialog: bool,
    pub expand_radius: u32,
    pub show_contract_dialog: bool,
    pub contract_radius: u32,
    pub show_stroke_dialog: bool,
    pub stroke_width: u32,
    pub stroke_position: u8, // 0: Center, 1: Inside, 2: Outside

    // ── Brush Preset Shelf ──
    pub presets: Vec<aurelia_core::brush::BrushPreset>,
    /// Optional RGB proof profile; the viewport then shows an approximate 8-bit simulation.
    pub soft_proof: Option<aurelia_core::IccProfile>,
    pub active_preset_idx: Option<usize>,
    pub show_save_preset_dialog: bool,
    pub new_preset_name: String,
    /// Durable user gradient presets.
    pub gradient_presets: Vec<aurelia_core::brush::GradientPreset>,
    pub active_gradient_preset_idx: Option<usize>,
    /// Last preset import/save error, shown in the shelf instead of silently ignoring it.
    pub preset_error: Option<String>,
    /// Layer-style presets, loaded from `styles.aurp`; separate from the brush library.
    pub style_presets: Vec<aurelia_core::style_store::StylePreset>,
    pub style_preset_error: Option<String>,
    pub style_preset_name: String,
    /// Selected preset row for rename/move, and the name being edited.
    pub style_preset_index: Option<usize>,
    pub style_preset_rename: String,
    pub show_preset_manager: bool,

    // ── Frame Animation & Timeline Strip ──
    pub timeline: aurelia_core::animation::AnimationTimeline,
    pub show_export_animation_dialog: bool,
    pub export_anim_fps: u32,
    pub export_anim_format: u8, // 0: GIF, 1: WebP, 2: PNG Sequence
    pub export_anim_loop: bool,
    /// Background animation export in progress, if any.
    pub export_job: Option<crate::export_job::ExportJob>,
    /// Cached result of probing the system FFmpeg encoders for the open export dialog.
    pub video_support: Option<aurelia_io::VideoEncoderSupport>,

    // ── Floating Mixing Scratchpad ──
    pub show_scratchpad: bool,
    pub scratchpad_w: u32,
    pub scratchpad_h: u32,
    pub scratchpad_pixels: Vec<u8>,
    pub scratchpad_texture: Option<egui::TextureHandle>,
    pub scratchpad_texture_dirty: bool,
    pub scratchpad_brush_size: f32,
    pub scratchpad_mode: u8, // 0: Paint, 1: Smudge / Water Mix, 2: Eyedropper, 3: Eraser
    pub scratchpad_bg_mode: u8, // 0: Dark Studio, 1: Pure White, 2: Transparent
    pub scratchpad_last_pos: Option<Vec2>,

    // ── Text Tool & Custom Fonts ──
    pub text: aurelia_core::brush::TextSettings,
    pub text_font: Option<ab_glyph::FontArc>,
    pub text_placement_pos: Option<Vec2>,
    pub text_live_preview: bool,
    pub active_text_layer_id: Option<aurelia_core::layer::LayerId>,
    pub text_box_dragging: bool,
    pub text_box_resizing_handle: Option<usize>, // 0: TopLeft, 1: TopRight, 2: BottomRight, 3: BottomLeft
    pub text_drag_start: Option<Vec2>,
    pub text_box_drag_initial_rect: Option<(f32, f32, f32, f32)>, // pos_x, pos_y, box_w, box_h
    pub show_text_hud: bool,
    pub show_shell_status_modal: Option<String>,

    // ── Navigator ──
    /// The navigator thumbnail, and the only owner of it.
    pub navigator_texture: Option<egui::TextureHandle>,
    /// Bumped by every content change. The navigator rebuilds only when this moves, so an idle
    /// frame costs no recomposite, no downsample and no texture upload.
    pub document_revision: u64,
    /// The revision `navigator_texture` currently reflects.
    pub navigator_revision: u64,
    /// The document size `navigator_texture` was built for.
    pub navigator_size: (u32, u32),
    /// The history generation `navigator_texture` was built at. Painting, filters, undo and
    /// redo all move this, so the thumbnail stays live without a dirty call at every call site.
    pub navigator_history: u64,
    /// The paper state `navigator_texture` was built for: `(background_value, is_transparent)`.
    pub navigator_paper: (u8, bool),
    /// Physical-pixel width the current `navigator_texture` was rendered at. A DPI change or a
    /// panel resize can move this without moving the document revision (#45).
    pub navigator_texture_w: u32,
}

/// Stable, case-insensitive tag for an autosave filename (FNV-1a over the full path).
fn autosave_tag(path: &Path) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in path.to_string_lossy().to_lowercase().as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// Recovery snapshots in `dir`, newest first. Missing directories yield an empty list.
fn snapshots_in(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut snapshots: Vec<(SystemTime, PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            let name = path.file_name()?.to_string_lossy();
            if !name.ends_with("-autosave.aur") {
                return None;
            }
            let modified = entry
                .metadata()
                .and_then(|metadata| metadata.modified())
                .unwrap_or(UNIX_EPOCH);
            Some((modified, path))
        })
        .collect();
    snapshots.sort_by(|left, right| right.0.cmp(&left.0).then_with(|| left.1.cmp(&right.1)));
    snapshots.into_iter().map(|(_, path)| path).collect()
}

impl AppState {
    pub fn new(width: u32, height: u32) -> Self {
        let doc = Document::new(width, height);
        let mut color_history = Vec::new();
        for &hex in DEFAULT_PALETTE.iter().take(12) {
            if let Some(c) = Color::from_hex(hex) {
                color_history.push(c);
            }
        }

        Self {
            session: DocumentSession::new(doc),
            active_session_id: 1,
            next_session_id: 2,
            parked_tabs: Vec::new(),
            tab_order: vec![1],
            pending_tab_close: None,
            pending_close_scope: None,
            brush: BrushSettings::default(),
            symmetry: SymmetryConfig::default(),
            selection: None,
            selection_mode: SelectionCombineMode::Replace,
            selection_undo: Vec::new(),
            selection_redo: Vec::new(),
            selection_pending: false,
            selection_redo_pending: false,
            selection_doc_depth: 0,
            color_slot_is_secondary: false,
            color_history,
            status_message: "Ready".to_string(),
            cursor_canvas_pos: Vec2::ZERO,
            show_help: false,
            show_about_dialog: false,
            show_ui_panels: true,
            show_gallery: false,
            mask_editing: false,
            mask_overlay: true,
            mask_overlay_texture: None,
            mask_overlay_dirty: true,

            show_grid: false,
            grid_size: 32,
            grid_opacity: 0.25,
            grid_origin: Vec2::ZERO,
            guides: Vec::new(),
            guides_locked: false,
            move_mode: MoveMode::SelectedLayer,
            snap_enabled: true,
            snap_to_guides: true,
            snap_to_layers: true,
            snap_to_ruler: true,
            ruler_snap_marker: None,
            snap_markers: Vec::new(),
            straight_ruler: None,
            ruler_draw: false,
            show_rulers: true,
            show_navigator: true,
            show_history_panel: true,
            flip_view_horizontal: false,
            left_panel_w: 268.0,
            right_panel_w: 324.0,
            left_panel_locked: false,
            right_panel_locked: false,
            header_h: 38.0,
            footer_h: 30.0,
            ui_ppp: 1.0,
            perspective: {
                let mut p = aurelia_core::perspective::PerspectiveConfig::default();
                p.init_for_canvas(width, height);
                p
            },
            show_perspective_dock: false,
            active_adjustment_modal: None,

            show_new_canvas_dialog: false,
            new_canvas_preset_idx: 0,
            new_canvas_w: 1920,
            new_canvas_h: 1080,
            new_canvas_lock_aspect: false,
            new_canvas_aspect_ratio: 1920.0 / 1080.0,
            new_canvas_bg_mode: 0,
            new_canvas_format: PixelFormat::Srgb8,

            show_resize_canvas_dialog: false,
            resize_canvas_w: width,
            resize_canvas_h: height,
            resize_scale_mode: false,
            resize_bilinear: true,
            resize_scale_styles: true,
            resize_anchor_center: true,

            wand_tolerance: 24,
            wand_contiguous: true,
            wand_sample_all_layers: false,

            reference_mode: ReferenceMode::CanvasTracing,
            reference_image: None,
            ref_texture: None,
            show_ref_window: false,
            ref_zoom: 1.0,
            ref_pan: Vec2::ZERO,
            ref_backlight: false,
            ref_backlight_mode: 0,

            tracing_enabled: false,
            tracing_opacity: 0.5,
            tracing_pos: Vec2::ZERO,
            tracing_scale: 1.0,
            tracing_as_underlay: false,
            tracing_locked: false,

            is_painting: false,
            last_paint_pos: None,
            stroke_pixels_backup: None,
            is_space_panning: false,
            pan_drag_start: None,
            property_session: None,
            pending_file_action: None,
            pending_open_path: None,
            system_fonts: Vec::new(),
            pending_edit_action: None,
            recent_files: Vec::new(),
            autosave_enabled: true,
            autosave_interval_secs: 120,
            last_autosave: Instant::now(),
            undo_budget_mb: (HistoryStack::DEFAULT_MAX_BYTES / (1024 * 1024)) as u32,
            show_preferences_dialog: false,
            preferences_draft: PreferencesDraft::default(),
            preferences_error: None,
            tenbit_enabled: false,
            discord_presence: false,
            discord_presence_configured: false,
            discord_show_project_name: false,
            clipboard: None,
            clipboard_sync_pending: false,
            style_edit: None,
            text_edit: None,
            show_discord_presence_dialog: false,
            window_action: None,
            is_maximized: false,
            jpeg_quality: 90,
            sprite_columns: 4,
            export_format: 0,
            drag_start_canvas_pos: None,
            polygon_points: Vec::new(),
            crop_box: None,

            // Filter defaults
            active_filter_modal: ActiveFilterModal::None,
            filter_original_pixels: None,
            filter_preview_active: true,

            filter_hue_shift: 0.0,
            filter_saturation_scale: 1.0,
            filter_lightness_shift: 0.0,

            filter_brightness: 0.0,
            filter_contrast: 0.0,

            filter_cyan_red: 0.0,
            filter_magenta_green: 0.0,
            filter_yellow_blue: 0.0,

            filter_posterize_levels: 6,
            filter_threshold_val: 128,

            filter_blur_radius: 4.0,
            filter_sharpen_amount: 1.0,
            filter_unsharp_radius: 2.5,
            filter_unsharp_amount: 1.2,
            filter_unsharp_threshold: 3.0,

            filter_noise_intensity: 0.25,
            filter_noise_colored: false,

            filter_vignette_radius: 0.8,
            filter_vignette_softness: 0.6,
            filter_vignette_darkness: 0.75,

            filter_chromatic_shift: 4.0,
            filter_chromatic_angle: 0.0,

            filter_levels_black: 0.0,
            filter_levels_white: 1.0,
            filter_levels_gamma: 1.0,
            filter_colorize_hue: 200.0,
            filter_colorize_saturation: 0.55,
            filter_pixelate_block: 8,
            filter_motion_distance: 12,
            filter_motion_angle: 0.0,

            transform_session: TransformSession::default(),

            lasso_points: Vec::new(),
            show_feather_dialog: false,
            feather_radius: 5,
            show_expand_dialog: false,
            expand_radius: 5,
            show_contract_dialog: false,
            contract_radius: 5,
            show_stroke_dialog: false,
            stroke_width: 3,
            stroke_position: 0, // Center

            presets: aurelia_core::brush::BrushPreset::default_library(),
            soft_proof: None,
            active_preset_idx: Some(0),
            show_save_preset_dialog: false,
            new_preset_name: String::new(),
            gradient_presets: aurelia_core::brush::GradientPreset::default_library(),
            active_gradient_preset_idx: Some(0),
            preset_error: None,
            style_presets: Vec::new(),
            style_preset_error: None,
            style_preset_name: String::new(),
            style_preset_index: None,
            style_preset_rename: String::new(),
            show_preset_manager: false,

            timeline: aurelia_core::animation::AnimationTimeline::new(width, height),
            show_export_animation_dialog: false,
            export_anim_fps: 12,
            export_anim_format: 0,
            export_anim_loop: true,
            export_job: None,
            video_support: None,

            show_scratchpad: false,
            scratchpad_w: 360,
            scratchpad_h: 360,
            scratchpad_pixels: vec![24, 28, 42, 255].repeat(360 * 360),
            scratchpad_texture: None,
            scratchpad_texture_dirty: true,
            scratchpad_brush_size: 14.0,
            scratchpad_mode: 0,
            scratchpad_bg_mode: 0,
            scratchpad_last_pos: None,

            text: aurelia_core::brush::TextSettings::default(),
            text_font: aurelia_core::rasterizer::StrokeRasterizer::load_font(None, None),
            text_placement_pos: Some(Vec2::new(50.0, 50.0)),
            text_live_preview: true,
            active_text_layer_id: None,
            text_box_dragging: false,
            text_box_resizing_handle: None,
            text_drag_start: None,
            text_box_drag_initial_rect: None,
            show_text_hud: true,
            show_shell_status_modal: None,

            navigator_texture: None,
            document_revision: 0,
            navigator_revision: u64::MAX,
            navigator_size: (0, 0),
            navigator_history: u64::MAX,
            navigator_paper: (0, false),
            navigator_texture_w: 0,
        }
    }

    pub fn load_custom_font(&mut self, path: &str) -> bool {
        if let Some(font) = aurelia_core::rasterizer::StrokeRasterizer::load_font(None, Some(path))
        {
            let filename = std::path::Path::new(path)
                .file_name()
                .map(|f| f.to_string_lossy().to_string())
                .unwrap_or_else(|| path.to_string());
            self.text.font_name = filename;
            self.text.font_path = Some(path.to_string());
            self.text_font = Some(font);
            self.sync_active_text_layer();
            self.set_status(format!("Loaded custom font: {}", self.text.font_name));
            true
        } else {
            self.set_status("Failed to load font: invalid TTF/OTF file");
            false
        }
    }

    pub fn select_text_layer(&mut self, id: aurelia_core::layer::LayerId) {
        self.active_text_layer_id = Some(id);
        self.session.document.active_layer_id = id;
        if let Some(layer) = self.session.document.get_layer(id) {
            if let Some(ref config) = layer.text {
                self.text.content = config.content.clone();
                self.text.font_name = config.font_family.clone();
                self.text.font_size = config.font_size;
                self.text.align = config.align;
                self.text.line_spacing = config.line_spacing;
                self.text.letter_spacing = config.letter_spacing;
                self.text_placement_pos = Some(Vec2::new(config.pos_x, config.pos_y));
                self.brush.primary_color = Color::from_rgba8(
                    config.color[0],
                    config.color[1],
                    config.color[2],
                    config.color[3],
                );
            }
        }
        self.begin_text_edit(id);
    }

    pub fn create_text_layer_at(
        &mut self,
        pos: Vec2,
        box_size: Option<Vec2>,
    ) -> aurelia_core::layer::LayerId {
        let (box_w, box_h) = match box_size {
            Some(sz) => (sz.x.max(0.0), sz.y.max(0.0)),
            None => (0.0, 0.0),
        };
        // A new type layer starts empty, like Photoshop's Type tool: the previous text is not
        // copied into it, and nothing is rendered until the user types.
        self.text.content.clear();
        let config = aurelia_core::layer::TextLayerConfig {
            content: String::new(),
            font_family: self.text.font_name.clone(),
            font_size: self.text.font_size,
            color: self.brush.primary_color.to_rgba8(),
            align: self.text.align,
            line_spacing: self.text.line_spacing,
            letter_spacing: self.text.letter_spacing,
            box_w,
            box_h,
            pos_x: pos.x,
            pos_y: pos.y,
        };
        let id = self
            .session
            .document
            .add_text_layer(None, config.clone(), None);
        if let Some(font) = &self.text_font {
            self.session
                .document
                .update_text_layer_config(id, config, font);
        }
        // Creating a type layer is a document change: it participates in undo and dirty state.
        if let Some(index) = self
            .session
            .document
            .layers
            .iter()
            .position(|layer| layer.id == id)
        {
            let layer = self.session.document.layers[index].clone();
            self.session
                .history
                .push(Box::new(aurelia_core::history::AddLayerCommand {
                    layer,
                    insert_index: index,
                }));
        }
        self.select_text_layer(id);
        self.mark_canvas_dirty();
        self.set_status("Text layer created - type to add text");
        id
    }

    /// Ends text editing, discarding an empty type layer.
    ///
    /// Clicking away from a text box must not leave a blank layer behind (Photoshop and GIMP
    /// both drop an empty type layer on commit), and it must not stack a new empty layer on
    /// top of the one being edited.
    /// Starts (or switches) a text-edit gesture. Called when a text layer is selected, created or
    /// typed into; `finish_text_edit` records the whole gesture as one undo step.
    pub fn begin_text_edit(&mut self, id: aurelia_core::layer::LayerId) {
        if self
            .text_edit
            .as_ref()
            .is_some_and(|session| session.layer_id == id)
        {
            return;
        }
        self.finish_text_edit();
        let Some(layer) = self.session.document.get_layer(id) else {
            return;
        };
        self.text_edit = Some(TextEditSession {
            layer_id: id,
            pixels_before: layer.storage_bytes(),
            text_before: layer.text.clone(),
        });
    }

    /// Commits the open text gesture as one undo step. A gesture that changed nothing records
    /// nothing.
    pub fn finish_text_edit(&mut self) {
        let Some(session) = self.text_edit.take() else {
            return;
        };
        let Some(layer) = self.session.document.get_layer(session.layer_id) else {
            return;
        };
        let pixels_after = layer.storage_bytes();
        let text_after = layer.text.clone();
        if pixels_after == session.pixels_before && text_after == session.text_before {
            return;
        }
        self.session
            .history
            .push(Box::new(aurelia_core::history::TextLayerCommand {
                layer_id: session.layer_id,
                pixels_before: session.pixels_before,
                pixels_after,
                text_before: session.text_before,
                text_after,
            }));
    }

    pub fn commit_active_text(&mut self) {
        let Some(id) = self.active_text_layer_id else {
            return;
        };
        // Only fold content into the layer when this commit closes a real gesture. Syncing
        // unconditionally would auto-open a new session and push a second, identical step.
        let had_session = self
            .text_edit
            .as_ref()
            .is_some_and(|session| session.layer_id == id);
        if had_session {
            self.sync_active_text_layer();
        }
        let content_empty = self
            .session
            .document
            .get_layer(id)
            .and_then(|layer| layer.text.as_ref())
            .map(|config| config.content.trim().is_empty())
            .unwrap_or(false);
        let before_had_content = self
            .text_edit
            .as_ref()
            .filter(|session| session.layer_id == id)
            .and_then(|session| session.text_before.as_ref())
            .map(|config| !config.content.trim().is_empty())
            .unwrap_or(false);
        if content_empty && !before_had_content {
            // A type layer that never had text is dropped on commit, as before. The deletion is
            // recorded so undo can bring the (empty) layer back and then remove its creation.
            self.text_edit = None;
            self.active_text_layer_id = None;
            if let Some(index) = self
                .session
                .document
                .layers
                .iter()
                .position(|layer| layer.id == id)
            {
                let layer = self.session.document.layers[index].clone();
                if self.session.document.delete_layer(id).is_some() {
                    self.session.history.push(Box::new(
                        aurelia_core::history::DeleteLayerCommand {
                            layer,
                            previous_index: index,
                        },
                    ));
                }
            }
            self.mark_canvas_dirty();
            return;
        }
        // Clearing an existing type layer keeps it (undoable) instead of deleting user data.
        if had_session {
            self.finish_text_edit();
        }
        self.active_text_layer_id = None;
        self.mark_canvas_dirty();
    }

    pub fn sync_active_text_layer(&mut self) {
        let active_id = self.active_text_layer_id.or_else(|| {
            self.session.document.active_layer().and_then(|l| {
                if l.is_text() {
                    Some(l.id)
                } else {
                    None
                }
            })
        });
        if let Some(id) = active_id {
            if self.text_edit.as_ref().map(|session| session.layer_id) != Some(id) {
                self.begin_text_edit(id);
            }
            self.active_text_layer_id = Some(id);
            if let Some(layer) = self.session.document.get_layer_mut(id) {
                if let Some(mut config) = layer.text.clone() {
                    config.content = self.text.content.clone();
                    config.font_family = self.text.font_name.clone();
                    config.font_size = self.text.font_size;
                    config.color = self.brush.primary_color.to_rgba8();
                    config.align = self.text.align;
                    config.line_spacing = self.text.line_spacing;
                    config.letter_spacing = self.text.letter_spacing;

                    layer.text = Some(config.clone());
                    if let Some(font) = &self.text_font {
                        aurelia_core::rasterizer::StrokeRasterizer::rasterize_text_layer_config(
                            layer, &config, font,
                        );
                    }
                    self.mark_canvas_dirty();
                }
            }
        }
    }

    pub fn rasterize_active_text_layer(&mut self) -> bool {
        let active_id = self.session.document.active_layer_id;
        if self.session.document.rasterize_text_layer(active_id) {
            self.active_text_layer_id = None;
            self.mark_canvas_dirty();
            self.set_status("Rasterized text layer to standard pixel bitmap");
            true
        } else {
            false
        }
    }

    pub fn place_text_on_canvas(&mut self) -> bool {
        let pos = self.text_placement_pos.unwrap_or_else(|| {
            Vec2::new(
                (self.session.document.width as f32 * 0.1).max(20.0),
                (self.session.document.height as f32 * 0.1).max(20.0),
            )
        });

        self.create_text_layer_at(pos, None);
        true
    }

    /// Records that the document's pixels changed, so the navigator rebuilds next frame.
    ///
    /// This is the only signal the thumbnail has: pan and zoom deliberately do not bump it,
    /// because the thumbnail shows the document, not the viewport (the viewport is drawn as a
    /// framing box on top).
    pub fn mark_canvas_dirty(&mut self) {
        self.document_revision = self.document_revision.wrapping_add(1);
    }

    /// Physical-pixel width the navigator texture should be rendered at (#45).
    ///
    /// The dock width is stored in physical pixels, so this follows both the panel size and the
    /// monitor DPI: at 200% the same panel must carry twice the pixels or the preview is a
    /// stretched 320 px image. Clamped so a very wide dock cannot make the downsample dominate
    /// the frame and a tiny dock does not produce a useless texture.
    pub fn navigator_target_width(&self) -> u32 {
        let dock = if self.right_panel_w > 0.0 {
            self.right_panel_w
        } else {
            324.0 * self.ui_ppp.max(1.0)
        };
        (dock * 0.92).round().clamp(160.0, 720.0) as u32
    }

    /// Whether the navigator thumbnail must be rebuilt this frame.
    ///
    /// `navigator_revision` starts at `u64::MAX`, so the first frame always refreshes; after
    /// that only a content, size, paper or DPI/dock-size change does.
    pub fn navigator_needs_refresh(&self) -> bool {
        self.navigator_revision != self.document_revision
            || self.navigator_size != (self.session.document.width, self.session.document.height)
            || self.navigator_history != self.session.history.generation()
            || self.navigator_paper
                != (
                    self.session.document.background_value,
                    self.session.document.is_transparent,
                )
            || self.navigator_texture_w != self.navigator_target_width()
    }

    /// Records that the thumbnail now reflects the current document.
    pub fn note_navigator_refreshed(&mut self) {
        self.navigator_revision = self.document_revision;
        self.navigator_size = (self.session.document.width, self.session.document.height);
        self.navigator_history = self.session.history.generation();
        self.navigator_paper = (
            self.session.document.background_value,
            self.session.document.is_transparent,
        );
        self.navigator_texture_w = self.navigator_target_width();
    }

    /// Applies a per-monitor DPI transition, preserving what the viewport frames (#45, #46).
    ///
    /// `zoom` and `pan` are physical pixels, so leaving them alone across a DPI change makes the
    /// document appear to shrink and the view jump. Scaling both by the same ratio as the window
    /// keeps the visible canvas fraction identical. The navigator texture width is invalidated
    /// so the next refresh happens at the new resolution instead of upscaling an old thumbnail.
    pub fn apply_dpi_scale(&mut self, old_scale: f32, new_scale: f32) {
        let old_scale = old_scale.max(0.01);
        let new_scale = new_scale.max(0.01);
        let ratio = new_scale / old_scale;
        if (ratio - 1.0).abs() < 0.001 {
            self.ui_ppp = new_scale;
            return;
        }
        self.ui_ppp = new_scale;
        self.left_panel_w *= ratio;
        self.right_panel_w *= ratio;
        self.header_h *= ratio;
        self.footer_h *= ratio;
        self.session.zoom = (self.session.zoom * ratio).clamp(0.05, 8.0);
        self.session.pan *= ratio;
        // Force a rebuild: the old texture was rasterised for the previous DPI.
        self.navigator_texture_w = 0;
    }

    // ── Animation Timeline Management ──
    pub fn select_animation_frame(&mut self, idx: usize) {
        if idx < self.timeline.frames.len() {
            self.timeline.sync_from_document(&self.session.document);
            self.timeline.current_frame_idx = idx;
            self.timeline.sync_to_document(&mut self.session.document);
            self.set_status(format!(
                "Frame {} / {}",
                idx + 1,
                self.timeline.frames.len()
            ));
        }
    }

    pub fn add_animation_frame(&mut self) {
        self.timeline.sync_from_document(&self.session.document);
        let new_idx = self
            .timeline
            .add_frame(self.session.document.width, self.session.document.height);
        self.timeline.sync_to_document(&mut self.session.document);
        self.set_status(format!(
            "Added frame {} / {}",
            new_idx + 1,
            self.timeline.frames.len()
        ));
    }

    pub fn duplicate_animation_frame(&mut self) {
        self.timeline.sync_from_document(&self.session.document);
        let new_idx = self.timeline.duplicate_current_frame();
        self.timeline.sync_to_document(&mut self.session.document);
        self.set_status(format!(
            "Duplicated frame {} / {}",
            new_idx + 1,
            self.timeline.frames.len()
        ));
    }

    pub fn delete_animation_frame(&mut self) {
        if self.timeline.delete_current_frame() {
            self.timeline.sync_to_document(&mut self.session.document);
            self.set_status(format!(
                "Frame deleted. ({} frames left)",
                self.timeline.frames.len()
            ));
        }
    }

    pub fn reorder_animation_frame(&mut self, from: usize, to: usize) {
        self.timeline.sync_from_document(&self.session.document);
        self.timeline.move_frame(from, to);
        self.timeline.sync_to_document(&mut self.session.document);
        self.set_status(format!("Reordered frame {} to {}", from + 1, to + 1));
    }

    pub fn step_next_frame(&mut self) {
        self.timeline.sync_from_document(&self.session.document);
        self.timeline.step_next_frame();
        self.timeline.sync_to_document(&mut self.session.document);
    }

    pub fn step_prev_frame(&mut self) {
        self.timeline.sync_from_document(&self.session.document);
        self.timeline.step_prev_frame();
        self.timeline.sync_to_document(&mut self.session.document);
    }

    pub fn toggle_animation_playback(&mut self) {
        self.timeline.is_playing = !self.timeline.is_playing;
        let state_str = if self.timeline.is_playing {
            "Playing"
        } else {
            "Paused"
        };
        self.set_status(format!("Animation {}", state_str));
    }

    pub fn toggle_onion_skin(&mut self) {
        self.timeline.onion_skin_enabled = !self.timeline.onion_skin_enabled;
        let state_str = if self.timeline.onion_skin_enabled {
            "ON"
        } else {
            "OFF"
        };
        self.set_status(format!("Onion Skinning: {}", state_str));
    }

    pub fn select_preset(&mut self, idx: usize) {
        if idx < self.presets.len() {
            let p = &self.presets[idx];
            let prim = self.brush.primary_color;
            let sec = self.brush.secondary_color;
            self.brush = p.settings.clone();
            self.brush.primary_color = prim;
            self.brush.secondary_color = sec;
            self.active_preset_idx = Some(idx);
            self.set_status(format!("Loaded brush preset: {}", p.name));
        }
    }

    /// Converts every raster/text layer to `destination` and records one undo step that restores
    /// both the pixels and the document's profile. Assigning never goes through this path.
    pub fn convert_document_profile(
        &mut self,
        destination: &aurelia_core::IccProfile,
        description: &'static str,
    ) -> Result<(), String> {
        let before_profile = self.session.document.icc_profile().map(<[u8]>::to_vec);
        let before: Vec<(u64, Vec<u8>)> = self
            .session
            .document
            .layers
            .iter()
            .filter(|layer| layer.is_raster() || layer.is_text())
            .map(|layer| (layer.id, layer.storage_bytes()))
            .collect();
        self.session
            .document
            .convert_to_profile(destination)
            .map_err(|error| error.to_string())?;
        let after: std::collections::HashMap<u64, Vec<u8>> = self
            .session
            .document
            .layers
            .iter()
            .filter(|layer| layer.is_raster() || layer.is_text())
            .map(|layer| (layer.id, layer.storage_bytes()))
            .collect();
        let deltas: Vec<_> = before
            .into_iter()
            .filter_map(|(id, pixels)| {
                let after = after.get(&id)?.clone();
                Some(aurelia_core::history::LayerPixelsDeltaCommand::new(
                    id,
                    description,
                    pixels,
                    after,
                ))
            })
            .collect();
        let after_profile = self.session.document.icc_profile().map(<[u8]>::to_vec);
        let command = aurelia_core::history::ProfileConversionCommand::new(
            description,
            before_profile,
            after_profile,
            deltas,
        );
        if command.is_empty() {
            self.set_status("Document is already in that colour space");
            return Ok(());
        }
        self.session.history.push(Box::new(command));
        self.mark_canvas_dirty();
        self.set_status(format!("{description} (undo available)"));
        Ok(())
    }

    /// Assigns an ICC profile to the document without moving pixels.
    pub fn attach_icc_profile(
        &mut self,
        bytes: &[u8],
        path: &std::path::Path,
    ) -> Result<(), String> {
        self.session
            .document
            .set_icc_profile(bytes.to_vec())
            .map_err(|error| error.to_string())?;
        self.mark_canvas_dirty();
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("profile");
        self.set_status(format!("Assigned colour profile: {name}"));
        Ok(())
    }

    /// Decodes `.abr`/`.gbr` bytes and appends one preset per sampled stamp.
    ///
    /// Imported stamps are session-only by design: the brush preferences format does not carry
    /// embedded bitmaps, so `stamp` is skipped during serialization rather than silently turning
    /// an imported shape into a procedural round brush on the next launch.
    pub fn import_brush_file(
        &mut self,
        bytes: &[u8],
        path: &std::path::Path,
    ) -> Result<usize, String> {
        let stamps = aurelia_core::decode_brush_file(bytes, Some(path))
            .map_err(|error| error.to_string())?;
        let imported = stamps.len();
        for stamp in stamps {
            let size = stamp.width.max(stamp.height).clamp(1, 512) as f32;
            let settings = aurelia_core::brush::BrushSettings {
                tool: aurelia_core::brush::ToolType::Brush,
                size,
                hardness: 1.0,
                spacing: 0.12,
                stamp: Some(stamp.clone()),
                ..Default::default()
            };
            self.presets.push(aurelia_core::brush::BrushPreset {
                name: stamp.name.clone(),
                icon: "◉".to_string(),
                category: "Imported".to_string(),
                description: format!(
                    "Imported {} x {} stamp from {}",
                    stamp.width,
                    stamp.height,
                    path.display()
                ),
                settings,
            });
        }
        if imported > 0 {
            self.select_preset(self.presets.len() - 1);
            self.persist_presets();
        }
        Ok(imported)
    }

    /// Load the durable preset library. A missing file keeps the factory defaults; a corrupt
    /// file is reported and leaves the in-memory defaults untouched.
    pub fn load_presets(&mut self) {
        let path = Self::preset_path();
        if !path.is_file() {
            return;
        }
        match aurelia_core::load_library(&path) {
            Ok(library) => {
                self.presets = library.brushes;
                self.gradient_presets = library.gradients;
                self.active_preset_idx = if self.presets.is_empty() {
                    None
                } else {
                    Some(0)
                };
                self.active_gradient_preset_idx = if self.gradient_presets.is_empty() {
                    None
                } else {
                    Some(0)
                };
                self.preset_error = None;
            }
            Err(error) => {
                self.preset_error = Some(format!("Could not load presets: {error}"));
            }
        }
    }

    pub fn preset_path() -> std::path::PathBuf {
        Self::autosave_dir()
            .parent()
            .map(|dir| dir.join("presets.aurp"))
            .unwrap_or_else(|| std::env::temp_dir().join("aurelia-presets.aurp"))
    }

    fn preset_library(&self) -> aurelia_core::PresetLibrary {
        aurelia_core::PresetLibrary {
            brushes: self.presets.clone(),
            gradients: self.gradient_presets.clone(),
        }
    }

    fn persist_presets(&mut self) -> bool {
        match aurelia_core::save_library(&Self::preset_path(), &self.preset_library()) {
            Ok(()) => {
                self.preset_error = None;
                true
            }
            Err(error) => {
                self.preset_error = Some(format!("Could not save presets: {error}"));
                false
            }
        }
    }

    /// Persist in-memory preset edits from the preset manager.
    pub fn save_preset_library(&mut self) -> Result<(), String> {
        if self.persist_presets() {
            Ok(())
        } else {
            Err(self
                .preset_error
                .clone()
                .unwrap_or_else(|| "Could not save presets".to_string()))
        }
    }

    pub fn save_current_as_preset(&mut self, name: &str) {
        let name_trimmed = name.trim();
        if name_trimmed.is_empty() {
            self.preset_error = Some("A preset name is required".to_string());
            return;
        }
        let icon = match self.brush.tool {
            aurelia_core::brush::ToolType::Pencil => "✎",
            aurelia_core::brush::ToolType::Watercolor => "≋",
            aurelia_core::brush::ToolType::Chalk => "░",
            aurelia_core::brush::ToolType::Spray => "⁕",
            aurelia_core::brush::ToolType::Smudge => "≈",
            _ => "✦",
        };
        let new_preset = aurelia_core::brush::BrushPreset {
            name: name_trimmed.to_string(),
            icon: icon.to_string(),
            category: "Custom".to_string(),
            description: format!("Custom user preset (Size: {:.1}px)", self.brush.size),
            settings: self.brush.clone(),
        };
        self.presets.push(new_preset);
        self.active_preset_idx = Some(self.presets.len() - 1);
        if self.persist_presets() {
            self.set_status(format!("Saved custom preset: {name_trimmed}"));
        }
    }

    pub fn delete_preset(&mut self, index: usize) {
        if index >= self.presets.len() {
            self.preset_error = Some("Preset no longer exists".to_string());
            return;
        }
        let removed = self.presets.remove(index);
        self.active_preset_idx = if self.presets.is_empty() {
            None
        } else {
            Some(index.min(self.presets.len() - 1))
        };
        if self.persist_presets() {
            self.set_status(format!("Deleted preset: {}", removed.name));
        }
    }

    pub fn rename_preset(&mut self, index: usize, name: &str) {
        let name = name.trim();
        if name.is_empty() {
            self.preset_error = Some("A preset name is required".to_string());
            return;
        }
        let Some(preset) = self.presets.get_mut(index) else {
            self.preset_error = Some("Preset no longer exists".to_string());
            return;
        };
        preset.name = name.to_string();
        if self.persist_presets() {
            self.set_status(format!("Renamed preset: {name}"));
        }
    }

    pub fn save_current_as_gradient_preset(&mut self, name: &str) {
        let name = name.trim();
        if name.is_empty() {
            self.preset_error = Some("A preset name is required".to_string());
            return;
        }
        self.gradient_presets
            .push(aurelia_core::brush::GradientPreset {
                name: name.to_string(),
                description: "Custom gradient preset".to_string(),
                gradient_type: self.brush.gradient_type,
                dither: self.brush.gradient_dither,
                primary_color: self.brush.primary_color,
                secondary_color: self.brush.secondary_color,
            });
        self.active_gradient_preset_idx = Some(self.gradient_presets.len() - 1);
        if self.persist_presets() {
            self.set_status(format!("Saved gradient preset: {name}"));
        }
    }

    pub fn apply_gradient_preset(&mut self, index: usize) {
        let Some(preset) = self.gradient_presets.get(index).cloned() else {
            self.preset_error = Some("Gradient preset no longer exists".to_string());
            return;
        };
        self.brush.gradient_type = preset.gradient_type;
        self.brush.gradient_dither = preset.dither;
        self.brush.primary_color = preset.primary_color;
        self.brush.secondary_color = preset.secondary_color;
        self.active_gradient_preset_idx = Some(index);
        self.set_status(format!("Loaded gradient preset: {}", preset.name));
    }

    pub fn delete_gradient_preset(&mut self, index: usize) {
        if index >= self.gradient_presets.len() {
            self.preset_error = Some("Gradient preset no longer exists".to_string());
            return;
        }
        let removed = self.gradient_presets.remove(index);
        self.active_gradient_preset_idx = if self.gradient_presets.is_empty() {
            None
        } else {
            Some(index.min(self.gradient_presets.len() - 1))
        };
        if self.persist_presets() {
            self.set_status(format!("Deleted gradient preset: {}", removed.name));
        }
    }

    pub fn rename_gradient_preset(&mut self, index: usize, name: &str) {
        let name = name.trim();
        if name.is_empty() {
            self.preset_error = Some("A preset name is required".to_string());
            return;
        }
        let Some(preset) = self.gradient_presets.get_mut(index) else {
            self.preset_error = Some("Gradient preset no longer exists".to_string());
            return;
        };
        preset.name = name.to_string();
        if self.persist_presets() {
            self.set_status(format!("Renamed gradient preset: {name}"));
        }
    }

    pub fn import_preset_library(&mut self, path: &std::path::Path) -> Result<(), String> {
        let library = aurelia_core::load_library(path).map_err(|error| error.to_string())?;
        self.presets = library.brushes;
        self.gradient_presets = library.gradients;
        self.active_preset_idx = if self.presets.is_empty() {
            None
        } else {
            Some(0)
        };
        self.active_gradient_preset_idx = if self.gradient_presets.is_empty() {
            None
        } else {
            Some(0)
        };
        if self.persist_presets() {
            self.set_status("Imported preset library");
            Ok(())
        } else {
            Err(self
                .preset_error
                .clone()
                .unwrap_or_else(|| "Could not save imported presets".to_string()))
        }
    }

    pub fn export_preset_library(&mut self, path: &std::path::Path) -> Result<(), String> {
        aurelia_core::save_library(path, &self.preset_library())
            .map_err(|error| error.to_string())?;
        self.preset_error = None;
        self.set_status("Exported preset library");
        Ok(())
    }

    pub fn reset_presets_to_default(&mut self) {
        self.presets = aurelia_core::brush::BrushPreset::default_library();
        self.gradient_presets = aurelia_core::brush::GradientPreset::default_library();
        self.active_preset_idx = Some(0);
        self.active_gradient_preset_idx = Some(0);
        self.select_preset(0);
        self.persist_presets();
        self.set_status("Reset preset shelf to factory defaults");
    }

    pub fn from_document(doc: Document) -> Self {
        let (w, h) = (doc.width, doc.height);
        let mut s = Self::new(w, h);
        s.session.document = doc;
        s.sync_editor_from_document();
        s
    }

    /// Copies the UI-only guide/ruler layout into the document immediately before saving.
    pub fn sync_editor_to_document(&mut self) {
        self.session.document.editor = EditorState {
            guides: self
                .guides
                .iter()
                .map(|guide| GuideLine {
                    vertical: guide.orientation == GuideOrientation::Vertical,
                    position: guide.position,
                })
                .collect(),
            grid_origin: [self.grid_origin.x, self.grid_origin.y],
            straight_ruler: self.straight_ruler.map(|ruler| StraightRulerState {
                origin: [ruler.origin.x, ruler.origin.y],
                angle_rad: ruler.angle_rad,
                length: ruler.length,
            }),
        };
    }

    /// Restores the persisted guide/ruler layout after a document load.
    pub fn sync_editor_from_document(&mut self) {
        let editor = self.session.document.editor.clone();
        self.guides = editor
            .guides
            .iter()
            .map(|guide| Guide {
                orientation: if guide.vertical {
                    GuideOrientation::Vertical
                } else {
                    GuideOrientation::Horizontal
                },
                position: guide.position,
            })
            .collect();
        self.grid_origin = Vec2::new(editor.grid_origin[0], editor.grid_origin[1]);
        self.straight_ruler = editor.straight_ruler.map(|ruler| StraightRuler {
            origin: Vec2::new(ruler.origin[0], ruler.origin[1]),
            angle_rad: ruler.angle_rad,
            length: ruler.length,
        });
    }

    pub fn reset_view(&mut self) {
        self.session.pan = Vec2::ZERO;
        self.session.zoom = 1.0;
        self.set_status("View reset to 100%");
    }

    pub fn viewport_center_offset(&self) -> Vec2 {
        if self.show_ui_panels {
            let bottom = if self.timeline.is_enabled {
                88.0
            } else {
                self.footer_h.max(24.0)
            };
            let ruler = if self.show_rulers {
                crate::design::RULER_PX
            } else {
                0.0
            };
            Vec2::new(
                (self.left_panel_w - self.right_panel_w + ruler) * 0.5,
                (self.header_h - bottom + ruler) * 0.5,
            )
        } else {
            Vec2::ZERO
        }
    }

    /// Visible canvas area in window pixels: `[x0, y0, x1, y1]`.
    ///
    /// Reads the dock widths the UI actually painted this frame, so resizing a
    /// side panel keeps the canvas clip, hit-testing and rulers aligned.
    pub fn viewport_rect(&self, win_w: usize, win_h: usize) -> [usize; 4] {
        if self.show_ui_panels {
            let bottom = if self.timeline.is_enabled {
                88.0
            } else {
                self.footer_h.max(24.0)
            };
            let ruler = if self.show_rulers {
                crate::design::RULER_PX
            } else {
                0.0
            };
            // The ruler strips are drawn *inside* this rect, along its top and left
            // edges, so the rect itself starts at the panel edge. Adding the ruler
            // here as well left a dead ruler-wide gap beside the left panel and header.
            let _ = ruler;
            let vx0 = (self.left_panel_w.max(0.0) as usize).min(win_w);
            let vy0 = (self.header_h.max(0.0) as usize).min(win_h);
            let vx1 = win_w
                .saturating_sub(self.right_panel_w.max(0.0) as usize)
                .max(vx0);
            let vy1 = win_h.saturating_sub(bottom as usize).max(vy0);
            [vx0, vy0, vx1, vy1]
        } else {
            [0, 0, win_w, win_h]
        }
    }

    pub fn viewport_center(&self, win_w: f32, win_h: f32) -> Vec2 {
        Vec2::new(win_w * 0.5, win_h * 0.5) + self.session.pan + self.viewport_center_offset()
    }

    /// The visible slice of the canvas in **normalised canvas coordinates** (0..1 per axis).
    ///
    /// Derived from the same `viewport_rect` and `viewport_center` the renderer clips and
    /// maps with, so the navigator frames exactly what is on screen. Values are returned
    /// unclamped: a viewport larger than the canvas legitimately reports outside 0..1, and
    /// the caller clamps only when drawing.
    pub fn viewport_canvas_fraction(&self, win_w: usize, win_h: usize) -> (f32, f32, f32, f32) {
        let [x0, y0, x1, y1] = self.viewport_rect(win_w, win_h);
        let center = self.viewport_center(win_w as f32, win_h as f32);
        let zoom = self.session.zoom.max(0.0001);
        let doc_w = (self.session.document.width.max(1)) as f32;
        let doc_h = (self.session.document.height.max(1)) as f32;

        // Renderer mapping: canvas = (screen - center) / zoom + doc / 2.
        let axis = |screen: f32, center: f32, extent: f32| {
            ((screen - center) / zoom + extent * 0.5) / extent
        };
        (
            axis(x0 as f32, center.x, doc_w),
            axis(y0 as f32, center.y, doc_h),
            axis(x1 as f32, center.x, doc_w),
            axis(y1 as f32, center.y, doc_h),
        )
    }

    /// The zoom at which the document exactly fits the visible viewport.
    ///
    /// Uses `viewport_rect`, not the window: "Fit" used to subtract a magic margin from the
    /// whole window and then scale by 0.92, which left the canvas smaller than the space it
    /// had and off-centre whenever the timeline was open.
    pub fn fit_zoom(&self, win_w: f32, win_h: f32) -> f32 {
        let [x0, y0, x1, y1] = self.viewport_rect(win_w as usize, win_h as usize);
        let available_w = (x1.saturating_sub(x0)).max(1) as f32;
        let available_h = (y1.saturating_sub(y0)).max(1) as f32;
        let doc_w = (self.session.document.width.max(1)) as f32;
        let doc_h = (self.session.document.height.max(1)) as f32;
        (available_w / doc_w)
            .min(available_h / doc_h)
            .clamp(0.05, 8.0)
    }

    pub fn reset_view_centered(&mut self, win_w: f32, win_h: f32) {
        self.session.pan = Vec2::ZERO;
        self.session.zoom = self.fit_zoom(win_w, win_h);
        self.set_status(format!("Fit to screen ({:.0}%)", self.session.zoom * 100.0));
    }

    /// Centres the view on a canvas point.
    ///
    /// `viewport_center()` already carries the panel offset, so shifting `pan` by the target's
    /// distance from the document centre puts that point at the viewport's midpoint.
    pub fn pan_to_canvas_center(&mut self, target_canvas_pos: Vec2) {
        let canvas_size = Vec2::new(
            self.session.document.width as f32,
            self.session.document.height as f32,
        );
        self.session.pan = -(target_canvas_pos - canvas_size * 0.5) * self.session.zoom;
    }

    /// Pans by a screen-space delta, in physical pixels.
    ///
    /// Used by the navigator's drag: dragging the viewport box right moves the view right,
    /// which moves the document left on screen.
    pub fn pan_by_screen_delta(&mut self, delta: Vec2) {
        self.session.pan -= delta;
    }

    /// Changes zoom while keeping the canvas point under `anchor` (physical pixels) fixed.
    ///
    /// Without this a wheel zoom drifts away from the cursor: the anchor has to be resolved
    /// against the *old* zoom before the scale changes.
    pub fn zoom_at(&mut self, new_zoom: f32, anchor: Vec2, win_w: f32, win_h: f32) {
        let new_zoom = new_zoom.clamp(0.05, 8.0);
        let offset = self.viewport_center_offset();
        let origin = Vec2::new(win_w * 0.5, win_h * 0.5) + offset;
        let center = origin + self.session.pan;
        let ratio = new_zoom / self.session.zoom.max(0.0001);
        let center_after = anchor - (anchor - center) * ratio;
        self.session.pan = center_after - origin;
        self.session.zoom = new_zoom;
    }

    pub fn theme_accent_color(&self) -> Color {
        self.session.document.theme.accent_color()
    }

    pub fn set_status(&mut self, msg: impl Into<String>) {
        self.status_message = msg.into();
    }

    pub fn swap_colors(&mut self) {
        std::mem::swap(
            &mut self.brush.primary_color,
            &mut self.brush.secondary_color,
        );
        self.set_status("Swapped primary and secondary colors");
    }

    /// Restores the shared brush shape and dynamics to their defaults (#42).
    pub fn reset_brush_settings(&mut self) {
        self.brush.reset_brush();
        self.set_status("Brush settings reset to defaults");
    }

    /// Restores the active tool's settings to their defaults (#42).
    ///
    /// Wand and fill keep their tolerance in `AppState`, so they are reset here rather than in
    /// `BrushSettings`. Tools with nothing to reset report that instead of a false success.
    pub fn reset_current_tool_settings(&mut self) {
        let tool = self.brush.tool;
        let resettable = self.brush.reset_tool();
        match tool {
            aurelia_core::brush::ToolType::Wand
            | aurelia_core::brush::ToolType::Marquee
            | aurelia_core::brush::ToolType::Lasso => {
                self.wand_tolerance = 24;
                self.wand_contiguous = true;
                self.wand_sample_all_layers = false;
                self.set_status(format!("{} settings reset to defaults", tool.label()));
            }
            aurelia_core::brush::ToolType::Fill => {
                self.wand_tolerance = 24;
                self.set_status("Fill settings reset to defaults");
            }
            _ if resettable => {
                self.set_status(format!("{} settings reset to defaults", tool.label()));
            }
            _ => {
                self.set_status(format!(
                    "{} has no adjustable settings to reset",
                    tool.label()
                ));
            }
        }
    }

    /// True when the active layer has a mask that freehand strokes can edit.
    pub fn active_mask_available(&self) -> bool {
        self.session
            .document
            .active_layer()
            .and_then(|layer| layer.mask.as_ref())
            .is_some()
    }

    /// Toggles mask editing, refusing when there is no mask to edit.
    pub fn toggle_mask_editing(&mut self) {
        if self.mask_editing {
            self.mask_editing = false;
            self.set_status("Editing layer pixels");
        } else if self.active_mask_available() {
            self.mask_editing = true;
            self.set_status("Editing layer mask — brush strokes write mask alpha");
        } else {
            self.set_status("Add a layer mask before painting on it");
        }
        self.mask_overlay_dirty = true;
    }

    /// The grey level a mask stroke paints: white reveals, black conceals, and the eraser
    /// always conceals regardless of the paint colour.
    fn mask_paint_value(&self) -> u8 {
        if self.brush.tool == aurelia_core::brush::ToolType::Eraser {
            return 0;
        }
        let [r, g, b, _] = self.brush.primary_color.to_rgba8();
        (0.299 * r as f32 + 0.587 * g as f32 + 0.114 * b as f32).round() as u8
    }

    fn paint_mask_with(
        &mut self,
        paint: impl FnOnce(
            &mut aurelia_core::layer::LayerMask,
            f32,
            f32,
            f32,
            u8,
            Option<&SelectionMask>,
        ),
    ) {
        let target = self.mask_paint_value();
        let radius = (self.brush.effective_size(1.0) * 0.5).max(0.5);
        let hardness = self.brush.hardness;
        let opacity = self.brush.opacity;
        let Self {
            session,
            selection,
            mask_overlay_dirty,
            ..
        } = self;
        let document = &mut session.document;
        let Some(mask) = document
            .active_layer_mut()
            .and_then(|layer| layer.mask.as_mut())
            .filter(|mask| mask.enabled)
        else {
            return;
        };
        paint(mask, radius, hardness, opacity, target, selection.as_ref());
        *mask_overlay_dirty = true;
    }

    /// Paints one mask dab at `pos` (#35).
    pub fn paint_mask_dab(&mut self, pos: Vec2) {
        self.paint_mask_with(move |mask, radius, hardness, opacity, target, selection| {
            mask.paint_dab(pos, radius, hardness, opacity, target, selection);
        });
    }

    /// Paints the mask along a stroke segment (#35), using the same dab cadence as pixels.
    pub fn paint_mask_segment(&mut self, from: Vec2, to: Vec2) {
        self.paint_mask_with(move |mask, radius, hardness, opacity, target, selection| {
            mask.paint_segment(from, to, radius, hardness, opacity, target, selection);
        });
    }

    pub fn push_color_history(&mut self, color: Color) {
        if self.color_history.first() == Some(&color) {
            return;
        }
        self.color_history.retain(|&c| c != color);
        self.color_history.insert(0, color);
        if self.color_history.len() > 18 {
            self.color_history.pop();
        }
    }

    pub fn screen_to_canvas(&self, screen_pos: Vec2, win_w: f32, win_h: f32) -> Vec2 {
        let center = self.viewport_center(win_w, win_h);
        let offset = screen_pos - center;
        let canvas_size = Vec2::new(
            self.session.document.width as f32,
            self.session.document.height as f32,
        );
        (offset / self.session.zoom) + (canvas_size * 0.5)
    }

    /// Adds a guide at the canvas centre. Used by the panel buttons and by a click in a ruler.
    pub fn add_guide(&mut self, orientation: GuideOrientation) {
        let position = match orientation {
            GuideOrientation::Horizontal => self.session.document.height as f32 * 0.5,
            GuideOrientation::Vertical => self.session.document.width as f32 * 0.5,
        };
        self.guides.push(Guide {
            orientation,
            position,
        });
        self.mark_editor_dirty();
    }

    pub fn clear_guides(&mut self) {
        self.guides.clear();
        self.mark_editor_dirty();
    }

    pub fn add_straight_ruler(&mut self) {
        let length = self
            .session
            .document
            .width
            .min(self.session.document.height) as f32
            * 0.65;
        let origin = Vec2::new(
            (self.session.document.width as f32 - length) * 0.5,
            self.session.document.height as f32 * 0.5,
        );
        self.straight_ruler = Some(StraightRuler {
            origin,
            angle_rad: 0.0,
            length: length.max(50.0),
        });
        self.ruler_draw = false;
        self.mark_editor_dirty();
    }

    pub fn remove_straight_ruler(&mut self) {
        self.straight_ruler = None;
        self.ruler_draw = false;
        self.mark_editor_dirty();
    }

    /// Applies an angle preset to the straight-edge ruler (#41).
    ///
    /// Presets are actions, not toggles: choosing the angle the ruler already has leaves it
    /// in place rather than deactivating it, and opening a ruler for the first time creates
    /// one so the preset is never a dead control.
    pub fn apply_ruler_preset(&mut self, degrees: f32) {
        if self.straight_ruler.is_none() {
            self.add_straight_ruler();
        }
        if let Some(ruler) = self.straight_ruler.as_mut() {
            ruler.angle_rad = degrees.to_radians();
        }
        self.mark_editor_dirty();
        self.set_status(format!("Ruler preset: {}°", degrees));
    }

    pub fn reset_grid_origin(&mut self) {
        self.grid_origin = Vec2::ZERO;
        self.mark_editor_dirty();
    }

    pub fn canvas_to_screen(&self, canvas_pos: Vec2, win_w: f32, win_h: f32) -> Vec2 {
        let center = self.viewport_center(win_w, win_h);
        let canvas_size = Vec2::new(
            self.session.document.width as f32,
            self.session.document.height as f32,
        );
        let offset = (canvas_pos - canvas_size * 0.5) * self.session.zoom;
        center + offset
    }

    /// Canvas position -> egui point-space position, for painting overlays with egui.
    /// `win_w`/`win_h` are the egui screen size in points.
    pub fn canvas_to_ui(&self, canvas_pos: Vec2, win_w: f32, win_h: f32) -> Vec2 {
        let ppp = self.ui_ppp.max(0.01);
        self.canvas_to_screen(canvas_pos, win_w * ppp, win_h * ppp) / ppp
    }

    pub fn fit_tracing_to_canvas(&mut self) {
        if let Some((rw, rh, _)) = self.reference_image {
            let scale_x = self.session.document.width as f32 / rw as f32;
            let scale_y = self.session.document.height as f32 / rh as f32;
            self.tracing_scale = scale_x.min(scale_y);
            let scaled_w = rw as f32 * self.tracing_scale;
            let scaled_h = rh as f32 * self.tracing_scale;
            self.tracing_pos = Vec2::new(
                (self.session.document.width as f32 - scaled_w) * 0.5,
                (self.session.document.height as f32 - scaled_h) * 0.5,
            );
            self.set_status("Tracing reference fit to canvas");
        }
    }

    pub fn center_tracing_on_canvas(&mut self) {
        if let Some((rw, rh, _)) = self.reference_image {
            let scaled_w = rw as f32 * self.tracing_scale;
            let scaled_h = rh as f32 * self.tracing_scale;
            self.tracing_pos = Vec2::new(
                (self.session.document.width as f32 - scaled_w) * 0.5,
                (self.session.document.height as f32 - scaled_h) * 0.5,
            );
            self.set_status("Tracing reference centered");
        }
    }

    /// The active layer's storage format, or the document's when nothing is active.
    pub fn active_layer_format(&self) -> PixelFormat {
        self.session
            .document
            .active_layer()
            .map(|layer| layer.format())
            .unwrap_or(self.session.document.pixel_format)
    }

    /// True when the active layer can be written through an 8-bit-only operation.
    ///
    /// On refusal it sets a status naming the operation and the document's format, and the
    /// caller must not touch the layer. This is the guard that keeps #13 from exposing the
    /// 8-bit-only paths as panics.
    pub fn require_8bit(&mut self, operation: &str) -> bool {
        if self.active_layer_format() == PixelFormat::Srgb8 {
            return true;
        }
        self.set_status(format!(
            "{operation} is 8-bit only; this document is 16-bit sRGB"
        ));
        false
    }

    /// A short label for the document's storage format, for the footer and the layer panel.
    pub fn document_format_label(&self) -> &'static str {
        match self.session.document.pixel_format {
            PixelFormat::Srgb8 => "RGBA8",
            PixelFormat::Srgb16 => "RGBA16",
        }
    }

    /// Backs up the active layer's pixels before opening a filter dialog
    pub fn begin_filter_modal(&mut self, modal: ActiveFilterModal) {
        if let Some(layer) = self.session.document.active_layer() {
            self.filter_original_pixels = Some(layer.storage_bytes());
            self.active_filter_modal = modal;
            self.filter_preview_active = true;
        }
    }

    /// Cancels filter modal and restores original layer pixels
    pub fn cancel_filter_modal(&mut self) {
        if let Some(orig) = self.filter_original_pixels.take() {
            if let Some(layer) = self.session.document.active_layer_mut() {
                layer.write_storage_bytes(0, &orig);
            }
        }
        self.active_filter_modal = ActiveFilterModal::None;
    }

    /// Commits the filter modal changes and registers to undo history
    pub fn apply_filter_modal(&mut self, filter_name: &'static str) {
        if let Some(before) = self.filter_original_pixels.take() {
            if let Some(layer) = self.session.document.active_layer() {
                let after = layer.storage_bytes();
                if before != after {
                    let cmd = Box::new(aurelia_core::history::LayerPixelsDeltaCommand::new(
                        layer.id,
                        filter_name,
                        before,
                        after,
                    ));
                    self.session.history.push(cmd);
                    self.set_status(format!("Applied {}", filter_name));
                }
            }
        }
        self.active_filter_modal = ActiveFilterModal::None;
    }

    /// Starts a Free Transform session on the active layer (or active selection mask)
    pub fn begin_transform_session(&mut self) {
        if let Some(layer) = self.session.document.active_layer() {
            let doc_w = self.session.document.width;
            let doc_h = self.session.document.height;

            // Determine content bounding box
            let mut min_x = doc_w;
            let mut max_x = 0;
            let mut min_y = doc_h;
            let mut max_y = 0;

            if let Some(sel) = &self.selection {
                for y in 0..doc_h {
                    for x in 0..doc_w {
                        if sel.is_selected(x, y) && layer_has_alpha(layer, x, y) {
                            min_x = min_x.min(x);
                            max_x = max_x.max(x);
                            min_y = min_y.min(y);
                            max_y = max_y.max(y);
                        }
                    }
                }
            } else {
                for y in 0..doc_h {
                    for x in 0..doc_w {
                        if layer_has_alpha(layer, x, y) {
                            min_x = min_x.min(x);
                            max_x = max_x.max(x);
                            min_y = min_y.min(y);
                            max_y = max_y.max(y);
                        }
                    }
                }
            }

            if min_x > max_x || min_y > max_y {
                // If entire layer is empty, default to canvas center 200x200
                min_x = (doc_w.saturating_sub(200)) / 2;
                max_x = (min_x + 200).min(doc_w.saturating_sub(1));
                min_y = (doc_h.saturating_sub(200)) / 2;
                max_y = (min_y + 200).min(doc_h.saturating_sub(1));
            }

            let patch_w = (max_x - min_x + 1).max(1);
            let patch_h = (max_y - min_y + 1).max(1);

            // One predicate for extraction and clearing, so a selection-shaped patch and the
            // hole it leaves behind always agree.
            let sel_opt = self.selection.as_ref();
            let keep = |x: u32, y: u32| sel_opt.is_none_or(|s| s.is_selected(x, y));
            let patch =
                TransformPatch::extract_from_layer(layer, min_x, min_y, patch_w, patch_h, &keep);
            let original_layer_pixels = layer.storage_bytes();

            let patch_origin = Vec2::new(min_x as f32, min_y as f32);
            let center = patch_origin + Vec2::new(patch_w as f32 * 0.5, patch_h as f32 * 0.5);

            let mut transform = AffineTransform2D::new(center);
            transform.pivot = center;

            let quad_src = [
                patch_origin,
                patch_origin + Vec2::new(patch_w as f32, 0.0),
                patch_origin + Vec2::new(patch_w as f32, patch_h as f32),
                patch_origin + Vec2::new(0.0, patch_h as f32),
            ];
            let quad = PerspectiveQuadTransform::new(quad_src, quad_src);

            let rows = 4;
            let cols = 4;
            let mesh_grid =
                MeshWarpGrid::new(rows, cols, patch_origin, patch_w as f32, patch_h as f32);

            let tps_source_pins = vec![
                patch_origin,
                patch_origin + Vec2::new(patch_w as f32, 0.0),
                patch_origin + Vec2::new(patch_w as f32, patch_h as f32),
                patch_origin + Vec2::new(0.0, patch_h as f32),
                center,
            ];
            let tps_target_pins = tps_source_pins.clone();
            let tps = ThinPlateSpline2D::solve(&tps_target_pins, &tps_source_pins);

            self.transform_session = TransformSession {
                is_active: true,
                mode: TransformMode::Affine,
                original_layer_pixels,
                extracted_patch: patch,
                patch_w,
                patch_h,
                patch_origin,
                transform,
                quad,
                mesh_grid,
                tps,
                tps_source_pins,
                tps_target_pins,
                interpolation: InterpolationMode::Bicubic,
                active_handle: None,
                drag_start_canvas_pos: Vec2::ZERO,
                initial_transform: transform,
                lock_aspect: false,
                grid_rows: rows,
                grid_cols: cols,
            };

            // Clear extracted pixels from active layer so transformed patch replaces them cleanly during preview
            if let Some(layer_mut) = self.session.document.active_layer_mut() {
                TransformPatch::clear_region(layer_mut, min_x, min_y, patch_w, patch_h, &keep);
            }

            self.update_transform_preview();
            self.set_status(
                "Free Transform & Warp: Drag handles / mesh pins | Enter to Apply, Esc to Cancel",
            );
        }
    }

    /// Re-renders the transformed patch onto active layer for live canvas preview
    pub fn update_transform_preview(&mut self) {
        if !self.transform_session.is_active {
            return;
        }
        let session = &self.transform_session;
        let orig = &session.original_layer_pixels;
        let patch = &session.extracted_patch;
        let pw = session.patch_w;
        let ph = session.patch_h;
        let origin = session.patch_origin;
        let mode = session.mode;
        let transform = session.transform;
        let quad = session.quad;
        let mesh_grid = &session.mesh_grid;
        let tps = &session.tps;
        let interp = session.interpolation;
        let sel_opt = self.selection.as_ref();
        let keep = |x: u32, y: u32| sel_opt.is_none_or(|s| s.is_selected(x, y));

        if let Some(layer) = self.session.document.active_layer_mut() {
            // Restore the exact pre-session storage, then clear the source region and draw one
            // transformed patch over it. Restoring first is what makes repeated previews
            // idempotent rather than compositing each preview over the previous one.
            if orig.len() != layer.storage_len() {
                return;
            }
            layer.write_storage_bytes(0, orig);
            TransformPatch::clear_region(layer, origin.x as u32, origin.y as u32, pw, ph, &keep);

            let render_mode = match mode {
                TransformMode::Affine => RenderMode::Affine(&transform),
                TransformMode::PerspectiveQuad => RenderMode::Quad(&quad),
                TransformMode::MeshGrid => RenderMode::Mesh(mesh_grid),
                TransformMode::ThinPlateSpline => RenderMode::Tps(tps),
            };
            patch.render_into(layer, pw, ph, origin, interp, render_mode);
        }
    }

    /// Sets transform deformation mode and synchronizes coordinates
    pub fn set_transform_mode(&mut self, mode: TransformMode) {
        if !self.transform_session.is_active {
            return;
        }
        self.transform_session.mode = mode;
        self.transform_session.active_handle = None;
        self.update_transform_preview();
        let mode_label = match mode {
            TransformMode::Affine => "Affine Free Transform (Box)",
            TransformMode::PerspectiveQuad => "Perspective Quad Distortion",
            TransformMode::MeshGrid => "Bicubic Mesh Grid Warp",
            TransformMode::ThinPlateSpline => "Thin Plate Spline (TPS) Landmark Warping",
        };
        self.set_status(format!("Active Transform Mode: {}", mode_label));
    }

    /// Resizes Mesh Grid density (e.g. 3x3, 4x4, 5x5, 8x8)
    pub fn set_transform_grid_density(&mut self, rows: usize, cols: usize) {
        if !self.transform_session.is_active {
            return;
        }
        self.transform_session.grid_rows = rows;
        self.transform_session.grid_cols = cols;
        self.transform_session.mesh_grid.resize_density(rows, cols);
        self.update_transform_preview();
        self.set_status(format!("Set Mesh Grid Density to {}×{}", cols, rows));
    }

    /// Resets current mode's deformation back to original unwarped state
    pub fn reset_transform_deformation(&mut self) {
        if !self.transform_session.is_active {
            return;
        }
        let origin = self.transform_session.patch_origin;
        let pw = self.transform_session.patch_w as f32;
        let ph = self.transform_session.patch_h as f32;
        let center = origin + Vec2::new(pw * 0.5, ph * 0.5);

        match self.transform_session.mode {
            TransformMode::Affine => {
                self.transform_session.transform = AffineTransform2D::new(center);
            }
            TransformMode::PerspectiveQuad => {
                let quad_src = [
                    origin,
                    origin + Vec2::new(pw, 0.0),
                    origin + Vec2::new(pw, ph),
                    origin + Vec2::new(0.0, ph),
                ];
                self.transform_session.quad = PerspectiveQuadTransform::new(quad_src, quad_src);
            }
            TransformMode::MeshGrid => {
                self.transform_session.mesh_grid.reset_grid();
            }
            TransformMode::ThinPlateSpline => {
                self.transform_session.tps_target_pins =
                    self.transform_session.tps_source_pins.clone();
                self.transform_session.tps = ThinPlateSpline2D::solve(
                    &self.transform_session.tps_target_pins,
                    &self.transform_session.tps_source_pins,
                );
            }
        }
        self.update_transform_preview();
        self.set_status("Reset active transform deformation");
    }

    /// Adds a new TPS landmark pin at canvas position
    pub fn add_tps_pin(&mut self, canvas_pos: Vec2) {
        if !self.transform_session.is_active {
            return;
        }
        self.transform_session.tps_source_pins.push(canvas_pos);
        self.transform_session.tps_target_pins.push(canvas_pos);
        self.transform_session.tps = ThinPlateSpline2D::solve(
            &self.transform_session.tps_target_pins,
            &self.transform_session.tps_source_pins,
        );
        self.update_transform_preview();
        self.set_status(format!(
            "Added TPS pin ({:.0}, {:.0})",
            canvas_pos.x, canvas_pos.y
        ));
    }

    /// Commits the transformation to layer and registers in history
    pub fn commit_transform_session(&mut self) {
        if !self.transform_session.is_active {
            return;
        }
        self.update_transform_preview();
        if let Some(layer) = self.session.document.active_layer() {
            let before = self.transform_session.original_layer_pixels.clone();
            let after = layer.storage_bytes();
            if before != after {
                let mode_name = match self.transform_session.mode {
                    TransformMode::Affine => "Free Transform",
                    TransformMode::PerspectiveQuad => "Perspective Quad Warp",
                    TransformMode::MeshGrid => "Mesh Grid Warp",
                    TransformMode::ThinPlateSpline => "TPS Landmark Warp",
                };
                let cmd = Box::new(aurelia_core::history::LayerPixelsDeltaCommand::new(
                    layer.id, mode_name, before, after,
                ));
                self.session.history.push(cmd);
                self.set_status(format!("Committed {}", mode_name));
            }
        }
        self.transform_session.is_active = false;
        self.transform_session.original_layer_pixels.clear();
        self.transform_session.extracted_patch = TransformPatch::Srgb8(Vec::new());
    }

    /// Cancels transformation and restores original layer pixels
    pub fn cancel_transform_session(&mut self) {
        if !self.transform_session.is_active {
            return;
        }
        if let Some(layer) = self.session.document.active_layer_mut() {
            // Storage bytes, not an 8-bit reconstruction: this restores a 16-bit layer exactly
            // and never changes its format or allocation.
            let original = &self.transform_session.original_layer_pixels;
            if original.len() == layer.storage_len() {
                layer.write_storage_bytes(0, original);
            }
        }
        self.transform_session.is_active = false;
        self.transform_session.extracted_patch = TransformPatch::Srgb8(Vec::new());
        self.set_status("Canceled Transform");
    }

    pub fn feather_selection(&mut self, radius: u32) {
        if let Some(mask) = &mut self.selection {
            mask.feather(radius);
            self.set_status(format!("Feathered selection ({}px)", radius));
        }
    }

    pub fn expand_selection(&mut self, radius: u32) {
        if let Some(mask) = &mut self.selection {
            mask.expand(radius);
            self.set_status(format!("Expanded selection ({}px)", radius));
        }
    }

    pub fn contract_selection(&mut self, radius: u32) {
        if let Some(mask) = &mut self.selection {
            mask.contract(radius);
            self.set_status(format!("Contracted selection ({}px)", radius));
        }
    }

    /// The mode a pointer gesture uses: an explicit Shift/Alt modifier overrides the menu
    /// mode for that gesture only, and the menu mode is the sticky default.
    pub fn effective_selection_mode(&self, shift: bool, alt: bool) -> SelectionCombineMode {
        match (shift, alt) {
            (true, true) => SelectionCombineMode::Intersect,
            (true, false) => SelectionCombineMode::Union,
            (false, true) => SelectionCombineMode::Subtract,
            (false, false) => self.selection_mode,
        }
    }

    /// Applies a newly drawn selection region under `mode` (#36).
    ///
    /// The resulting mask is exactly what [`SelectionMask::combined`] produces, which is also
    /// what any preview uses. An empty result clears the selection rather than leaving a
    /// zero-coverage mask behind, and a no-op change records no undo entry.
    pub fn commit_selection(&mut self, new: SelectionMask, mode: SelectionCombineMode) {
        let before = self.selection.clone();
        let after = match (&before, mode) {
            (_, SelectionCombineMode::Replace) => Some(new),
            (None, _) => Some(new),
            (Some(existing), _) => {
                if existing.width != new.width || existing.height != new.height {
                    self.set_status("Selection size does not match the canvas");
                    return;
                }
                Some(existing.combined(&new, mode))
            }
        };
        let after = after.filter(|mask| mask.has_selection());

        let unchanged = match (&before, &after) {
            (None, None) => true,
            (Some(old), Some(new)) => old.same_coverage(new),
            _ => false,
        };
        if unchanged {
            self.set_status(format!("Selection unchanged ({})", mode.short_label()));
            return;
        }

        if let Some(edit_source) = &after {
            if let Some(previous) = &before {
                // Keep the coverage change visible in the status: "3 px selected" is the only
                // confirmation that a Subtract did not remove everything.
                let before_px = previous.mask.iter().filter(|&&v| v > 0).count();
                let after_px = edit_source.mask.iter().filter(|&&v| v > 0).count();
                self.set_status(format!(
                    "Selection {} ({} → {} px selected)",
                    mode.short_label(),
                    before_px,
                    after_px
                ));
            } else {
                let count = edit_source.mask.iter().filter(|&&v| v > 0).count();
                self.set_status(format!(
                    "Selection {} ({} px selected)",
                    mode.short_label(),
                    count
                ));
            }
        } else if mode == SelectionCombineMode::Subtract {
            self.set_status("Selection removed (Subtract)");
        }

        self.selection = after.clone();
        self.selection_undo.push(SelectionEdit { before, after });
        self.selection_redo.clear();
        self.selection_redo_pending = false;
        self.selection_pending = true;
        self.selection_doc_depth = self.session.history.len();
    }

    /// Ctrl+Z target when the newest action was a selection edit.
    fn undo_selection_edit(&mut self) -> Option<&'static str> {
        let edit = self.selection_undo.pop()?;
        self.selection = edit.before.clone();
        self.selection_redo.push(edit);
        self.selection_pending = false;
        self.selection_redo_pending = true;
        Some("Selection")
    }

    fn redo_selection_edit(&mut self) -> Option<&'static str> {
        let edit = self.selection_redo.pop()?;
        self.selection = edit.after.clone();
        self.selection_undo.push(edit);
        self.selection_redo_pending = false;
        self.selection_pending = true;
        Some("Selection")
    }

    /// Unified undo: a selection change whose document-history depth is still current is
    /// undone first, then document history takes over.
    ///
    /// Depth, not generation, is the ordering key: a document edit pushes past the recorded
    /// depth, and undoing back to it makes the selection edit the newest action again. Undo
    /// does not discard the selection stack, so the ordering survives a document undo.
    pub fn undo_action(&mut self) -> Option<&'static str> {
        // A text gesture in progress must become a history step before it can be undone.
        self.finish_text_edit();
        if self.selection_pending
            && !self.selection_undo.is_empty()
            && self.session.history.len() == self.selection_doc_depth
        {
            return self.undo_selection_edit();
        }
        let action = self.session.history.undo(&mut self.session.document);
        if action.is_some() {
            if let Some(id) = self.active_text_layer_id {
                self.select_text_layer(id);
            }
            self.mark_canvas_dirty();
        }
        action
    }

    pub fn redo_action(&mut self) -> Option<&'static str> {
        self.finish_text_edit();
        if self.selection_redo_pending
            && !self.selection_redo.is_empty()
            && self.session.history.len() == self.selection_doc_depth
        {
            return self.redo_selection_edit();
        }
        let action = self.session.history.redo(&mut self.session.document);
        if action.is_some() {
            if let Some(id) = self.active_text_layer_id {
                self.select_text_layer(id);
            }
            self.mark_canvas_dirty();
        }
        action
    }

    // ── Clipboard (#v3.7.1) ──

    /// Copies the active layer through the selection (or whole layer) into the internal
    /// clipboard. Returns false when there is no raster/text layer to copy.
    pub fn copy_active_layer(&mut self) -> bool {
        let (width, height) = (self.session.document.width, self.session.document.height);
        let Some(layer) = self.session.document.active_layer() else {
            self.set_status("Nothing to copy: no active pixel layer");
            return false;
        };
        if !layer.is_raster() && !layer.is_text() {
            self.set_status("Nothing to copy: the active layer has no pixels");
            return false;
        }
        let Some(image) = ClipboardImage::from_layer(layer, width, height, self.selection.as_ref())
        else {
            self.set_status("Nothing to copy: the selection is empty");
            return false;
        };
        self.set_status(format!(
            "Copied {} x {} px ({})",
            image.width,
            image.height,
            format_label(image.format)
        ));
        self.clipboard = Some(image);
        self.clipboard_sync_pending = true;
        true
    }

    /// Cuts the active layer through the selection (or clears it), keeping the payload for
    /// paste. The clear is a normal undoable pixel edit.
    pub fn cut_active_layer(&mut self) -> bool {
        if !self.copy_active_layer() {
            return false;
        }
        let Some(layer) = self.session.document.active_layer_mut() else {
            return false;
        };
        let before = layer.storage_bytes();
        let selection = self.selection.clone();
        let (layer_w, layer_h) = (layer.width, layer.height);
        let (offset_x, offset_y) = (layer.offset_x, layer.offset_y);
        match layer.buffer_mut() {
            aurelia_core::layer::LayerBuffer::Srgb8(pixels) => {
                clear_region_8(
                    pixels,
                    layer_w,
                    layer_h,
                    offset_x,
                    offset_y,
                    selection.as_ref(),
                );
            }
            aurelia_core::layer::LayerBuffer::Srgb16(pixels) => {
                clear_region_16(
                    pixels,
                    layer_w,
                    layer_h,
                    offset_x,
                    offset_y,
                    selection.as_ref(),
                );
            }
        }
        let after = layer.storage_bytes();
        if before != after {
            let id = layer.id;
            self.session.history.push(Box::new(
                aurelia_core::history::LayerPixelsDeltaCommand::new(id, "Cut", before, after),
            ));
            self.set_status("Cut selection");
        }
        true
    }

    /// Copies the flattened visible document, honouring the selection as a mask.
    ///
    /// A 16-bit document (or a document containing a 16-bit layer) is flattened at 16 bits:
    /// Copy Merged must not be the one clipboard path that silently quantises to the 8-bit
    /// lattice when the internal clipboard is capable of keeping it.
    pub fn copy_merged(&mut self) {
        let (width, height) = (self.session.document.width, self.session.document.height);
        let sixteen_bit = self.session.document.pixel_format
            == aurelia_core::layer::PixelFormat::Srgb16
            || self
                .session
                .document
                .layers
                .iter()
                .any(|layer| layer.format() == aurelia_core::layer::PixelFormat::Srgb16);

        let bounds = self
            .selection
            .as_ref()
            .and_then(SelectionMask::bounds)
            .unwrap_or((0, 0, width, height));
        let (x0, y0, x1, y1) = bounds;
        // A selection can outlive the document it was made in (Open, canvas resize, crop), so
        // clamp it to the canvas before it is used as a slice bound.
        let (x0, y0) = (x0.min(width), y0.min(height));
        let (x1, y1) = (x1.min(width), y1.min(height));
        if x1 <= x0 || y1 <= y0 {
            self.set_status("Nothing to copy: the selection is empty");
            return;
        }
        let region_w = x1 - x0;
        let region_h = y1 - y0;

        if sixteen_bit {
            let mut merged = self.session.document.composite_layers_srgb16(true);
            if let Some(selection) = &self.selection {
                for y in 0..height {
                    for x in 0..width {
                        let coverage = selection.get_value(x, y) as u32;
                        let at = ((y * width + x) * 4) as usize;
                        if at + 3 < merged.len() {
                            merged[at + 3] =
                                ((merged[at + 3] as u32 * coverage + 127) / 255).min(65535) as u16;
                        }
                    }
                }
            }
            let mut region = Vec::with_capacity((region_w * region_h * 4) as usize);
            for y in y0..y1 {
                let row = ((y * width + x0) * 4) as usize;
                region.extend_from_slice(&merged[row..row + (region_w * 4) as usize]);
            }
            let Some(image) =
                ClipboardImage::from_rgba16(region_w, region_h, x0 as i32, y0 as i32, &region)
            else {
                self.set_status("Nothing to copy: the merged region is empty");
                return;
            };
            self.clipboard = Some(image);
        } else {
            let mut rgba = self.session.document.composite_layers(true);
            if let Some(selection) = &self.selection {
                for y in 0..height {
                    for x in 0..width {
                        let coverage = selection.get_value(x, y) as u32;
                        let at = ((y * width + x) * 4) as usize;
                        if at + 3 < rgba.len() {
                            rgba[at + 3] = ((rgba[at + 3] as u32 * coverage + 127) / 255) as u8;
                        }
                    }
                }
            }
            let mut region = Vec::with_capacity((region_w * region_h * 4) as usize);
            for y in y0..y1 {
                let row = ((y * width + x0) * 4) as usize;
                region.extend_from_slice(&rgba[row..row + (region_w * 4) as usize]);
            }
            self.clipboard =
                ClipboardImage::from_rgba8(region_w, region_h, x0 as i32, y0 as i32, &region);
        }
        self.clipboard_sync_pending = true;
        self.set_status(format!("Copied merged {} x {} px", region_w, region_h));
    }

    /// Pastes the internal clipboard as a new layer at its original canvas position.
    pub fn paste_clipboard(&mut self) -> bool {
        let Some(image) = self.clipboard.clone() else {
            return false;
        };
        self.paste_image(image)
    }

    /// Pastes an image read from another application's clipboard, centred on the canvas.
    pub fn paste_external_image(&mut self, width: u32, height: u32, rgba: &[u8]) -> bool {
        let origin_x = ((self.session.document.width as i32 - width as i32) / 2).max(0);
        let origin_y = ((self.session.document.height as i32 - height as i32) / 2).max(0);
        let Some(image) = ClipboardImage::from_rgba8(width, height, origin_x, origin_y, rgba)
        else {
            self.set_status("Clipboard image is empty or malformed");
            return false;
        };
        self.paste_image(image)
    }

    fn paste_image(&mut self, image: ClipboardImage) -> bool {
        let (width, height) = (self.session.document.width, self.session.document.height);
        let name = format!("Pasted Layer {}", self.session.document.layers.len() + 1);
        let id = self.session.document.add_layer(Some(name.clone()));
        let pasted = image.to_layer(id, name, width, height);
        if let Some(layer) = self.session.document.get_layer_mut(id) {
            *layer = pasted;
        }
        let insert_index = self.session.document.layers.len().saturating_sub(1);
        if let Some(layer) = self.session.document.get_layer(id).cloned() {
            self.session
                .history
                .push(Box::new(aurelia_core::history::AddLayerCommand {
                    layer,
                    insert_index,
                }));
        }
        self.set_status(format!(
            "Pasted {} x {} px as a new layer",
            image.width, image.height
        ));
        true
    }

    /// Starts (or joins) a style-edit gesture for `layer_id`, capturing the pre-edit stack.
    ///
    /// The UI calls this before the first mutation of a drag, then [`finish_layer_style_edit`]
    /// when the gesture ends, so a slider drag is one undo step rather than one per frame.
    pub fn begin_layer_style_edit(&mut self, layer_id: u64) {
        if self
            .style_edit
            .as_ref()
            .is_some_and(|session| session.layer_id == layer_id)
        {
            return;
        }
        // Switching layers mid-gesture must not abandon the previous transaction: commit it
        // first, so its styles stay undoable.
        if self.style_edit.is_some() {
            self.finish_layer_style_edit();
        }
        if let Some(before) = self
            .session
            .document
            .get_layer(layer_id)
            .map(|layer| layer.styles.clone())
        {
            self.style_edit = Some(StyleEditSession { layer_id, before });
            // The document is visibly modified as soon as a control moves, even though the
            // undo command is only pushed at the end of the gesture. Dirty tracking must see
            // that, or a close during the gesture loses the edit without an unsaved prompt.
            self.mark_editor_dirty();
        }
    }

    /// Commits an open style gesture if it belongs to a layer that is no longer active.
    pub fn finish_layer_style_edit_if_inactive(&mut self, active_layer_id: u64) {
        if self
            .style_edit
            .as_ref()
            .is_some_and(|session| session.layer_id != active_layer_id)
        {
            self.finish_layer_style_edit();
        }
    }

    /// Closes the open style gesture and records one undo step if anything changed.
    pub fn finish_layer_style_edit(&mut self) {
        let Some(session) = self.style_edit.take() else {
            return;
        };
        let Some(after) = self
            .session
            .document
            .get_layer(session.layer_id)
            .map(|layer| layer.styles.clone())
        else {
            return;
        };
        if after != session.before {
            self.session
                .history
                .push(Box::new(aurelia_core::history::LayerStyleCommand {
                    layer_id: session.layer_id,
                    before: session.before,
                    after,
                }));
        }
    }

    pub fn fill_selection_active_layer(&mut self) {
        if let Some(mask) = &self.selection {
            let color = self.brush.primary_color.to_rgba8();
            if let Some(layer) = self.session.document.active_layer_mut() {
                let before = layer.storage_bytes();
                mask.fill_selection_on_layer(layer, color);
                let after = layer.storage_bytes();
                if before != after {
                    let cmd = Box::new(aurelia_core::history::LayerPixelsDeltaCommand::new(
                        layer.id,
                        "Fill Selection",
                        before,
                        after,
                    ));
                    self.session.history.push(cmd);
                    self.set_status("Filled selection with primary color");
                }
            }
        }
    }

    pub fn clear_selection_active_layer(&mut self) {
        if let Some(mask) = &self.selection {
            let color = [0, 0, 0, 0];
            if let Some(layer) = self.session.document.active_layer_mut() {
                let before = layer.storage_bytes();
                mask.fill_selection_on_layer(layer, color);
                let after = layer.storage_bytes();
                if before != after {
                    let cmd = Box::new(aurelia_core::history::LayerPixelsDeltaCommand::new(
                        layer.id,
                        "Clear Selection",
                        before,
                        after,
                    ));
                    self.session.history.push(cmd);
                    self.set_status("Cleared selected pixels");
                }
            }
        }
    }

    pub fn stroke_selection_active_layer(&mut self, width: u32, position: u8) {
        if let Some(mask) = &self.selection {
            let color = self.brush.primary_color.to_rgba8();
            let pos = match position {
                1 => StrokePosition::Inside,
                2 => StrokePosition::Outside,
                _ => StrokePosition::Center,
            };
            if let Some(layer) = self.session.document.active_layer_mut() {
                let before = layer.storage_bytes();
                mask.stroke_selection_on_layer(layer, color, width, pos);
                let after = layer.storage_bytes();
                if before != after {
                    let cmd = Box::new(aurelia_core::history::LayerPixelsDeltaCommand::new(
                        layer.id,
                        "Stroke Selection",
                        before,
                        after,
                    ));
                    self.session.history.push(cmd);
                    self.set_status(format!("Stroked selection ({}px)", width));
                }
            }
        }
    }

    // ── Floating Mixing Scratchpad Operations ──
    pub fn clear_scratchpad(&mut self, bg_mode: u8) {
        self.scratchpad_bg_mode = bg_mode;
        let fill_color = match bg_mode {
            1 => [255, 255, 255, 255], // Pure White
            2 => [0, 0, 0, 0],         // Transparent
            _ => [24, 28, 42, 255],    // Dark Studio
        };
        for chunk in self.scratchpad_pixels.chunks_exact_mut(4) {
            chunk.copy_from_slice(&fill_color);
        }
        self.scratchpad_texture_dirty = true;
        self.set_status("Scratchpad cleared");
    }

    pub fn sample_scratchpad_pixel(&mut self, x: u32, y: u32) {
        if x < self.scratchpad_w && y < self.scratchpad_h {
            let idx = ((y * self.scratchpad_w + x) * 4) as usize;
            if idx + 3 < self.scratchpad_pixels.len() {
                let r = self.scratchpad_pixels[idx];
                let g = self.scratchpad_pixels[idx + 1];
                let b = self.scratchpad_pixels[idx + 2];
                let a = self.scratchpad_pixels[idx + 3];
                if a > 10 {
                    let color = Color::from_rgba8(r, g, b, 255);
                    self.brush.primary_color = color;
                    self.push_color_history(color);
                    self.set_status(format!("Sampled from Scratchpad: {}", color.to_hex()));
                }
            }
        }
    }

    pub fn paint_scratchpad_point(&mut self, pt: Vec2, prev_pt: Option<Vec2>, pressure: f32) {
        let w = self.scratchpad_w;
        let h = self.scratchpad_h;
        let radius = (self.scratchpad_brush_size * pressure * 0.5).max(1.0);
        let radius_sq = radius * radius;
        let hardness = self.brush.hardness.clamp(0.05, 0.95);
        let aa_fringe = 1.0_f32.min(radius * 0.5);
        let inner_r = (radius * hardness).min(radius - aa_fringe).max(0.0);
        let inner_radius_sq = inner_r * inner_r;
        let opacity = self.brush.opacity;
        let mode = self.scratchpad_mode;

        let min_x = ((pt.x - radius - 0.5).floor() as i32).max(0);
        let max_x = ((pt.x + radius + 0.5).ceil() as i32).min(w as i32 - 1);
        let min_y = ((pt.y - radius - 0.5).floor() as i32).max(0);
        let max_y = ((pt.y + radius + 0.5).ceil() as i32).min(h as i32 - 1);

        let color_rgba = self.brush.primary_color.to_rgba8();

        for py_i in min_y..=max_y {
            let y = py_i as u32;
            let dy_f = (y as f32 + 0.5) - pt.y;
            let dy_sq = dy_f * dy_f;
            if dy_sq > radius_sq {
                continue;
            }

            for px_i in min_x..=max_x {
                let x = px_i as u32;
                let dx_f = (x as f32 + 0.5) - pt.x;
                let d_sq = dx_f * dx_f + dy_sq;
                if d_sq <= radius_sq {
                    let d = d_sq.sqrt();
                    let alpha = if d_sq <= inner_radius_sq {
                        1.0
                    } else {
                        (1.0 - (d - inner_r) / (radius - inner_r).max(0.001)).clamp(0.0, 1.0)
                    } * opacity;

                    let idx = ((y * w + x) * 4) as usize;
                    if idx + 3 >= self.scratchpad_pixels.len() {
                        continue;
                    }

                    let dst = [
                        self.scratchpad_pixels[idx],
                        self.scratchpad_pixels[idx + 1],
                        self.scratchpad_pixels[idx + 2],
                        self.scratchpad_pixels[idx + 3],
                    ];

                    match mode {
                        1 => {
                            // Smudge / Water Color Blend
                            if let Some(prev) = prev_pt {
                                let drag_vec = pt - prev;
                                let drag_dist = drag_vec.length();
                                let shift = (drag_dist * 1.5).min(radius * 0.9);
                                let dir = if drag_dist > 0.001 {
                                    drag_vec / drag_dist
                                } else {
                                    Vec2::ZERO
                                };
                                let sx = (x as f32 - dir.x * shift).clamp(0.0, w as f32 - 1.0);
                                let sy = (y as f32 - dir.y * shift).clamp(0.0, h as f32 - 1.0);
                                let src = aurelia_core::rasterizer::sample_bilinear_rgba(
                                    &self.scratchpad_pixels,
                                    w,
                                    h,
                                    sx,
                                    sy,
                                );
                                let blended =
                                    BlendMode::Normal.composite_pixel(dst, src, alpha * 0.65);
                                self.scratchpad_pixels[idx..idx + 4].copy_from_slice(&blended);
                            }
                        }
                        3 => {
                            // Eraser
                            let current_a = dst[3] as f32 / 255.0;
                            let new_a = (current_a * (1.0 - alpha)).clamp(0.0, 1.0);
                            self.scratchpad_pixels[idx + 3] = (new_a * 255.0).round() as u8;
                        }
                        _ => {
                            // Normal Paint
                            let blended = BlendMode::Normal.composite_pixel(dst, color_rgba, alpha);
                            self.scratchpad_pixels[idx..idx + 4].copy_from_slice(&blended);
                        }
                    }
                }
            }
        }
        self.scratchpad_texture_dirty = true;
    }

    pub fn paint_scratchpad_stroke(&mut self, from: Vec2, to: Vec2, pressure: f32) {
        let dist = from.distance(to);
        let radius = (self.scratchpad_brush_size * pressure * 0.5).max(1.0);
        let step = (radius * 0.35).max(0.5);
        let steps = ((dist / step).ceil() as usize).max(1);
        let mut prev = Some(from);
        for i in 1..=steps {
            let t = i as f32 / steps as f32;
            let pos = from.lerp(to, t);
            self.paint_scratchpad_point(pos, prev, pressure);
            prev = Some(pos);
        }
    }
    // ─────────────────────────────────────────────────────────────────────
    // Document lifecycle & save safety
    // ─────────────────────────────────────────────────────────────────────

    /// True when the document has edits that are not on disk yet.
    ///
    /// Derived from the history generation counter, so it covers strokes,
    /// filters, layer operations and undo/redo without touching every call site.
    pub fn is_dirty(&self) -> bool {
        self.session.history.generation() != self.session.saved_generation
            || self.session.editor_dirty
    }

    /// Marks guide/ruler/grid changes as unsaved without touching pixel history.
    pub fn mark_editor_dirty(&mut self) {
        self.session.editor_dirty = true;
    }

    /// Records the current history generation as "written to disk".
    pub fn mark_saved(&mut self) {
        self.session.saved_generation = self.session.history.generation();
        self.session.editor_dirty = false;
        self.session.autosave_pending = false;
    }

    /// File name (or `Untitled.aur`) with a trailing `*` when there are unsaved edits.
    pub fn document_title(&self) -> String {
        let name = self
            .session
            .document_path
            .as_ref()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .unwrap_or("Untitled.aur")
            .to_string();
        if self.is_dirty() {
            format!("{} *", name)
        } else {
            name
        }
    }

    pub fn note_recent_file(&mut self, path: &std::path::Path) {
        self.recent_files.retain(|p| p != path);
        self.recent_files.insert(0, path.to_path_buf());
        self.recent_files.truncate(8);
    }

    /// Saves to an explicit path and updates path/recent/preferences bookkeeping.
    pub fn save_project_to(&mut self, path: &std::path::Path) -> Result<(), String> {
        // Resolve any open style gesture first: the live styles are already in the document,
        // but the undo command must be recorded before the saved generation is captured, or a
        // later finish would mark the just-saved document dirty again.
        self.finish_layer_style_edit();
        self.commit_layer_property_edit();
        self.finish_text_edit();
        // Snapshot the recovery path before the document gains its real name, so an
        // untitled document's snapshot is also cleaned up after "Save As".
        let previous_autosave = self.autosave_path();
        self.sync_editor_to_document();
        aurelia_io::save_project_file(&self.session.document, path).map_err(|e| e.to_string())?;
        self.session.document_path = Some(path.to_path_buf());
        self.mark_saved();
        let _ = std::fs::remove_file(&previous_autosave);
        self.note_recent_file(path);
        self.save_preferences();
        self.clear_autosave();
        self.set_status(format!("Saved to {}", path.display()));
        Ok(())
    }

    /// Forces the dirty state (used when restoring a crash-recovery snapshot).
    pub fn mark_dirty(&mut self) {
        self.session.saved_generation = u64::MAX;
        self.session.editor_dirty = true;
    }

    /// Saves to the already-known path without prompting. False when there is no path yet.
    pub fn quick_save(&mut self) -> bool {
        match self.session.document_path.clone() {
            Some(path) => self.save_project_to(&path).is_ok(),
            None => false,
        }
    }

    /// `%LOCALAPPDATA%\Aurelia\autosave` (temp dir fallback).
    pub fn autosave_dir() -> PathBuf {
        // Tests use a thread-local override so parallel tests cannot redirect each other; a
        // process-wide environment variable is only a portable-install escape hatch.
        #[cfg(test)]
        if let Some(dir) = TEST_AUTOSAVE_DIR.with(|dir| dir.borrow().clone()) {
            return dir;
        }
        if let Some(dir) = std::env::var_os("AURELIA_AUTOSAVE_DIR") {
            return PathBuf::from(dir);
        }
        let base = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        base.join("Aurelia").join("autosave")
    }

    /// `%LOCALAPPDATA%\Aurelia\autosave\<stem>-<path-hash>-autosave.aur`.
    ///
    /// The path hash matters: two projects named `poster.aur` in different folders used to share
    /// one snapshot, so a crash could restore the wrong artwork (or lose the newer one). The hash
    /// is FNV-1a over the lowercased full path, which is stable across runs and case-insensitive
    /// on Windows.
    pub fn autosave_path(&self) -> PathBuf {
        Self::session_autosave_path(&self.session)
    }

    fn session_autosave_stem(session: &DocumentSession) -> String {
        session
            .document_path
            .as_ref()
            .and_then(|path| path.file_stem())
            .map(|stem| stem.to_string_lossy().to_lowercase())
            .unwrap_or_else(|| "untitled".to_string())
    }

    fn session_autosave_path(session: &DocumentSession) -> PathBuf {
        let tag = match &session.document_path {
            Some(path) => autosave_tag(path),
            None => autosave_tag(Path::new("untitled")),
        };
        Self::autosave_dir().join(format!(
            "{}-{tag}-autosave.aur",
            Self::session_autosave_stem(session)
        ))
    }

    fn remove_session_autosave(session: &DocumentSession) {
        let path = Self::session_autosave_path(session);
        let _ = std::fs::remove_file(&path);
        // v3.9 and earlier named snapshots `<stem>-autosave.aur`; remove that too.
        if let Some(parent) = path.parent() {
            let legacy = parent.join(format!(
                "{}-autosave.aur",
                Self::session_autosave_stem(session)
            ));
            let _ = std::fs::remove_file(legacy);
        }
    }

    /// Recovery snapshots on disk, newest first.
    ///
    /// Startup recovery must not look only at the current document's path: on a fresh launch
    /// that path is `untitled-...`, so a named project's snapshot would never be offered.
    pub fn autosave_snapshots() -> Vec<PathBuf> {
        snapshots_in(&Self::autosave_dir())
    }

    /// Writes a recovery snapshot for every dirty tab when the interval has elapsed.
    pub fn maybe_autosave(&mut self) -> bool {
        if !self.autosave_enabled {
            return false;
        }
        let any_dirty = Self::session_dirty(&self.session)
            || self
                .parked_tabs
                .iter()
                .any(|tab| Self::session_dirty(&tab.session));
        if !any_dirty {
            return false;
        }
        if self.last_autosave.elapsed().as_secs() < self.autosave_interval_secs {
            return false;
        }
        self.last_autosave = Instant::now();
        self.sync_editor_to_document();
        let mut saved = 0u32;
        if Self::session_dirty(&self.session) {
            let path = Self::session_autosave_path(&self.session);
            if let Some(dir) = path.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            if aurelia_io::save_project_file(&self.session.document, &path).is_ok() {
                self.session.autosave_pending = true;
                saved += 1;
            }
        }
        for tab in &mut self.parked_tabs {
            if !Self::session_dirty(&tab.session) {
                continue;
            }
            let path = Self::session_autosave_path(&tab.session);
            if let Some(dir) = path.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            if aurelia_io::save_project_file(&tab.session.document, &path).is_ok() {
                tab.session.autosave_pending = true;
                saved += 1;
            }
        }
        if saved > 0 {
            self.set_status(format!("Auto-saved {saved} recovery snapshot(s)"));
            true
        } else {
            false
        }
    }

    /// Deletes the recovery snapshot after a successful real save.
    pub fn clear_autosave(&mut self) {
        Self::remove_session_autosave(&self.session);
        self.session.autosave_pending = false;
    }
    // ─────────────────────────────────────────────────────────────────────
    // Preferences (theme / JPEG quality / autosave / recent files)
    // ─────────────────────────────────────────────────────────────────────

    /// Opens the Preferences dialog with a fresh copy of the effective settings.
    pub fn open_preferences(&mut self) {
        self.preferences_draft = PreferencesDraft::from_state(self);
        self.preferences_error = None;
        self.show_preferences_dialog = true;
    }

    /// Validates the draft, applies it and persists it.
    ///
    /// Returns an error and changes nothing when the draft is invalid. If the values applied
    /// but the file could not be written, the error says so: the settings stay live for this
    /// session and the user is not told they were saved when they were not.
    pub fn apply_preferences(&mut self) -> Result<(), String> {
        let draft = self.preferences_draft;
        draft.validate()?;
        self.apply_preferences_values();

        self.try_save_preferences().map_err(|error| {
            format!("Settings applied for this session, but saving failed: {error}")
        })
    }

    /// Writes the validated draft into the live state. Split from [`apply_preferences`] so the
    /// setting mapping is testable without touching the user's preferences file.
    fn apply_preferences_values(&mut self) {
        let draft = self.preferences_draft;
        self.autosave_enabled = draft.autosave_enabled;
        self.autosave_interval_secs = draft.autosave_interval_secs;
        self.undo_budget_mb = draft.undo_budget_mb;
        self.session
            .history
            .set_max_bytes(draft.undo_budget_mb as usize * 1024 * 1024);
        self.jpeg_quality = draft.jpeg_quality;
        self.session.document.theme = draft.theme;
        self.tenbit_enabled = draft.tenbit_enabled;
    }

    pub fn preferences_path() -> PathBuf {
        Self::autosave_dir()
            .parent()
            .map(|d| d.join("preferences.txt"))
            .unwrap_or_else(|| std::env::temp_dir().join("aurelia-preferences.txt"))
    }

    pub fn load_preferences(&mut self) {
        if let Ok(text) = std::fs::read_to_string(Self::preferences_path()) {
            self.apply_preferences_text(&text);
        }
        self.load_presets();
    }

    /// Applies a preferences file body.
    ///
    /// Unknown keys and unparseable values are ignored so a newer or damaged file cannot stop
    /// startup, and every numeric field is clamped to the range the dialog exposes. Missing
    /// keys keep the defaults the state was constructed with.
    pub fn apply_preferences_text(&mut self, text: &str) {
        for line in text.lines() {
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let value = value.trim();
            match key.trim() {
                "theme" => {
                    self.session.document.theme = match value {
                        "1" => aurelia_core::color::ThemeMode::Dusk,
                        "2" => aurelia_core::color::ThemeMode::Ember,
                        _ => aurelia_core::color::ThemeMode::Dawn,
                    };
                }
                "jpeg_quality" => {
                    if let Ok(q) = value.parse::<u8>() {
                        self.jpeg_quality = q.clamp(1, 100);
                    }
                }
                "autosave" => self.autosave_enabled = value != "0",
                "left_panel_locked" => self.left_panel_locked = value == "1",
                "right_panel_locked" => self.right_panel_locked = value == "1",
                "discord_presence" => self.discord_presence = value == "1",
                "discord_show_project" => self.discord_show_project_name = value == "1",
                "tenbit" => self.tenbit_enabled = value == "1",
                "autosave_interval" => {
                    if let Ok(secs) = value.parse::<u64>() {
                        let (min, max) = AUTOSAVE_INTERVAL_RANGE;
                        self.autosave_interval_secs = secs.clamp(min, max);
                    }
                }
                "undo_budget_mb" => {
                    if let Ok(mb) = value.parse::<u32>() {
                        let (min, max) = UNDO_BUDGET_MB_RANGE;
                        self.undo_budget_mb = mb.clamp(min, max);
                        self.session
                            .history
                            .set_max_bytes(self.undo_budget_mb as usize * 1024 * 1024);
                    }
                }
                "recent" => {
                    if !value.is_empty() {
                        self.recent_files.push(PathBuf::from(value));
                    }
                }
                _ => {}
            }
        }
    }

    /// The full preferences file body. Pure, so tests can round-trip it without touching the
    /// user's real preferences.
    pub fn preferences_text(&self) -> String {
        let theme = match self.session.document.theme {
            aurelia_core::color::ThemeMode::Dusk => 1,
            aurelia_core::color::ThemeMode::Ember => 2,
            _ => 0,
        };
        let mut out = String::new();
        out.push_str(&format!("theme={}\n", theme));
        out.push_str(&format!("jpeg_quality={}\n", self.jpeg_quality));
        out.push_str(&format!(
            "autosave={}\n",
            if self.autosave_enabled { 1 } else { 0 }
        ));
        out.push_str(&format!(
            "left_panel_locked={}\n",
            if self.left_panel_locked { 1 } else { 0 }
        ));
        out.push_str(&format!(
            "right_panel_locked={}\n",
            if self.right_panel_locked { 1 } else { 0 }
        ));
        out.push_str(&format!(
            "discord_presence={}\n",
            if self.discord_presence { 1 } else { 0 }
        ));
        out.push_str(&format!(
            "discord_show_project={}\n",
            if self.discord_show_project_name { 1 } else { 0 }
        ));
        out.push_str(&format!(
            "tenbit={}\n",
            if self.tenbit_enabled { 1 } else { 0 }
        ));
        out.push_str(&format!(
            "autosave_interval={}\n",
            self.autosave_interval_secs
        ));
        out.push_str(&format!("undo_budget_mb={}\n", self.undo_budget_mb));
        for recent in &self.recent_files {
            out.push_str(&format!("recent={}\n", recent.display()));
        }
        out
    }

    /// Persists preferences, surfacing the I/O error for the dialog to report.
    pub fn try_save_preferences(&self) -> std::io::Result<()> {
        let path = Self::preferences_path();
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(&path, self.preferences_text())
    }

    /// Fire-and-forget save for the many call sites where a failed write is not actionable.
    pub fn save_preferences(&self) {
        let _ = self.try_save_preferences();
    }
}

impl Default for AppState {
    fn default() -> Self {
        Self::new(1920, 1080)
    }
}

#[cfg(test)]
mod viewport_geometry {
    use super::{AppState, GuideOrientation, MoveMode, StraightRuler};

    /// Panel-free window so the viewport is the whole window, which makes the numbers
    /// checkable by hand.
    fn full_window(doc_w: u32, doc_h: u32) -> AppState {
        let mut state = AppState::new(doc_w, doc_h);
        state.show_ui_panels = false;
        state.show_rulers = false;
        state
    }

    /// The renderer's inverse mapping, for asserting what is under a screen point.
    fn canvas_under(state: &AppState, screen: glam::Vec2, win_w: f32, win_h: f32) -> glam::Vec2 {
        let center = state.viewport_center(win_w, win_h);
        let doc = glam::Vec2::new(
            state.session.document.width as f32,
            state.session.document.height as f32,
        );
        (screen - center) / state.session.zoom + doc * 0.5
    }

    /// The framing box must be derived from the same geometry `render_canvas` clips with.
    #[test]
    fn navigator_framing_box_matches_the_renderer_viewport() {
        let mut state = full_window(100, 100);

        // 2x zoom in a window twice the document: exactly the whole canvas is visible.
        state.session.zoom = 2.0;
        state.session.pan = glam::Vec2::ZERO;
        let (x0, y0, x1, y1) = state.viewport_canvas_fraction(200, 200);
        assert!(
            (x0 - 0.0).abs() < 1e-4 && (y0 - 0.0).abs() < 1e-4,
            "top-left: {x0},{y0}"
        );
        assert!(
            (x1 - 1.0).abs() < 1e-4 && (y1 - 1.0).abs() < 1e-4,
            "bottom-right: {x1},{y1}"
        );

        // 1x zoom: the window shows twice the canvas, centred, so it extends half a canvas
        // beyond each edge. The function reports this unclamped; the caller clamps to draw.
        state.session.zoom = 1.0;
        let (x0, y0, x1, y1) = state.viewport_canvas_fraction(200, 200);
        assert!((x0 + 0.5).abs() < 1e-4, "left {x0}");
        assert!((y0 + 0.5).abs() < 1e-4, "top {y0}");
        assert!((x1 - 1.5).abs() < 1e-4, "right {x1}");
        assert!((y1 - 1.5).abs() < 1e-4, "bottom {y1}");

        // Panning right moves the visible slice right.
        state.session.pan = glam::Vec2::new(10.0, 0.0);
        let (x0, _, x1, _) = state.viewport_canvas_fraction(200, 200);
        assert!((x1 - x0 - 2.0).abs() < 1e-4, "the box keeps its width");
        assert!(x0 < -0.5, "panning right must move the box left: {x0}");
    }

    /// The normalized viewport slice and the renderer's canvas-to-screen mapping must agree at
    /// all four edges. This is the invariant the Navigator framing box and hit-testing share.
    #[test]
    fn viewport_fraction_edges_match_canvas_mapping() {
        let mut state = AppState::new(640, 480);
        state.show_ui_panels = true;
        state.show_rulers = true;
        state.left_panel_w = 240.0;
        state.right_panel_w = 300.0;
        state.header_h = 40.0;
        state.footer_h = 30.0;
        state.session.zoom = 1.7;
        state.session.pan = glam::Vec2::new(13.0, -7.0);

        let (win_w, win_h) = (1200.0_f32, 800.0_f32);
        let [vx0, vy0, vx1, vy1] = state.viewport_rect(win_w as usize, win_h as usize);
        let (fx0, fy0, fx1, fy1) = state.viewport_canvas_fraction(win_w as usize, win_h as usize);
        let doc_w = state.session.document.width as f32;
        let doc_h = state.session.document.height as f32;

        let p0 = state.canvas_to_screen(glam::Vec2::new(fx0 * doc_w, fy0 * doc_h), win_w, win_h);
        let p1 = state.canvas_to_screen(glam::Vec2::new(fx1 * doc_w, fy1 * doc_h), win_w, win_h);

        assert!(
            (p0.x - vx0 as f32).abs() < 0.01,
            "left edge: {} vs {vx0}",
            p0.x
        );
        assert!(
            (p0.y - vy0 as f32).abs() < 0.01,
            "top edge: {} vs {vy0}",
            p0.y
        );
        assert!(
            (p1.x - vx1 as f32).abs() < 0.01,
            "right edge: {} vs {vx1}",
            p1.x
        );
        assert!(
            (p1.y - vy1 as f32).abs() < 0.01,
            "bottom edge: {} vs {vy1}",
            p1.y
        );
    }

    /// Overlay coordinates are in egui points; the renderer and hit-testing are in physical
    /// pixels. Converting one way and back must land on the same canvas point at every DPI.
    #[test]
    fn canvas_to_ui_and_screen_agree_at_non_integer_dpi() {
        let mut state = AppState::new(320, 200);
        state.session.zoom = 1.3;
        state.session.pan = glam::Vec2::new(-9.0, 14.0);
        state.show_ui_panels = true;
        state.left_panel_w = 91.0;
        state.right_panel_w = 117.0;
        state.header_h = 33.0;
        state.footer_h = 27.0;

        let ppp = 1.5_f32;
        state.ui_ppp = ppp;
        let (win_w, win_h) = (900.0_f32, 600.0_f32);
        let canvas = glam::Vec2::new(123.0, 77.0);
        let screen = state.canvas_to_screen(canvas, win_w, win_h);
        let ui = state.canvas_to_ui(canvas, win_w / ppp, win_h / ppp);

        assert!(
            (ui.x * ppp - screen.x).abs() < 0.01,
            "x: {} vs {}",
            ui.x * ppp,
            screen.x
        );
        assert!(
            (ui.y * ppp - screen.y).abs() < 0.01,
            "y: {} vs {}",
            ui.y * ppp,
            screen.y
        );
    }

    /// Guides and the grid origin are session state, not document state.
    #[test]
    fn guides_and_grid_origin_are_session_only() {
        let mut state = AppState::new(200, 100);
        state.add_guide(GuideOrientation::Horizontal);
        state.add_guide(GuideOrientation::Vertical);
        assert_eq!(state.guides.len(), 2);
        assert_eq!(state.guides[0].position, 50.0);
        assert_eq!(state.guides[1].position, 100.0);

        state.grid_origin = glam::Vec2::new(17.0, 9.0);
        state.reset_grid_origin();
        assert_eq!(state.grid_origin, glam::Vec2::ZERO);

        assert_eq!(state.move_mode, MoveMode::SelectedLayer);
        assert!(!state.guides_locked);
        assert!(state.snap_enabled && state.snap_to_guides && state.snap_to_layers);

        state.clear_guides();
        assert!(state.guides.is_empty());
    }

    #[test]
    fn editor_layout_survives_document_sync() {
        let mut state = AppState::new(64, 64);
        state.add_guide(GuideOrientation::Vertical);
        state.add_guide(GuideOrientation::Horizontal);
        state.guides[0].position = 21.0;
        state.grid_origin = glam::Vec2::new(8.0, 13.0);
        state.add_straight_ruler();

        state.sync_editor_to_document();
        let restored = AppState::from_document(state.session.document.clone());

        assert_eq!(restored.guides, state.guides);
        assert_eq!(restored.grid_origin, state.grid_origin);
        assert_eq!(restored.straight_ruler, state.straight_ruler);
    }

    #[test]
    fn straight_ruler_constrains_points_to_its_segment() {
        let ruler = StraightRuler {
            origin: glam::Vec2::new(10.0, 20.0),
            angle_rad: 0.0,
            length: 100.0,
        };
        assert_eq!(
            ruler.constrain(glam::Vec2::new(60.0, 80.0)),
            glam::Vec2::new(60.0, 20.0)
        );
        assert_eq!(
            ruler.constrain(glam::Vec2::new(500.0, 20.0)),
            glam::Vec2::new(110.0, 20.0)
        );
        assert_eq!(
            ruler.constrain(glam::Vec2::new(-50.0, 20.0)),
            glam::Vec2::new(10.0, 20.0)
        );
    }

    /// Docks larger than the window must collapse to an empty rect, not invert it.
    #[test]
    fn tiny_window_clamps_viewport_rect() {
        let mut state = AppState::new(100, 100);
        state.show_ui_panels = true;
        state.left_panel_w = 500.0;
        state.right_panel_w = 500.0;
        state.header_h = 500.0;
        state.footer_h = 500.0;
        assert_eq!(state.viewport_rect(100, 100), [100, 100, 100, 100]);
    }

    /// "Fit" must target the viewport rect, not the window minus a fudge factor.
    #[test]
    fn fit_to_viewport_is_exact() {
        let mut state = full_window(100, 50);
        // Window 200x200, document 100x50: the limiting axis is width, 200/100 = 2.
        assert!((state.fit_zoom(200.0, 200.0) - 2.0).abs() < 1e-5);

        // A tall document is limited by height.
        let tall = full_window(50, 400);
        assert!((tall.fit_zoom(200.0, 200.0) - 0.5).abs() < 1e-5);

        // With panels the available rect shrinks, and the fit follows it exactly.
        state.show_ui_panels = true;
        state.left_panel_w = 40.0;
        state.right_panel_w = 60.0;
        state.header_h = 20.0;
        state.footer_h = 30.0;
        let [x0, y0, x1, y1] = state.viewport_rect(400, 300);
        let expected = ((x1 - x0) as f32 / 100.0).min((y1 - y0) as f32 / 50.0);
        assert!((state.fit_zoom(400.0, 300.0) - expected).abs() < 1e-5);

        // And reset_view_centered applies it and re-centres.
        state.session.pan = glam::Vec2::new(123.0, 45.0);
        state.reset_view_centered(400.0, 300.0);
        assert!(state.session.pan == glam::Vec2::ZERO, "fit must re-centre");
        assert!((state.session.zoom - expected).abs() < 1e-5);
    }

    /// A wheel zoom must keep the canvas point under the cursor where it is.
    #[test]
    fn zoom_at_keeps_the_anchor_pixel_fixed() {
        let mut state = full_window(400, 300);
        state.session.zoom = 1.0;
        state.session.pan = glam::Vec2::new(17.0, -9.0);
        let anchor = glam::Vec2::new(137.0, 88.0);
        let before = canvas_under(&state, anchor, 800.0, 600.0);

        state.zoom_at(2.5, anchor, 800.0, 600.0);

        assert!((state.session.zoom - 2.5).abs() < 1e-6);
        let after = canvas_under(&state, anchor, 800.0, 600.0);
        assert!(
            (after - before).length() < 1e-3,
            "the point under the cursor moved: {before:?} -> {after:?}"
        );
    }

    /// Dragging the navigator box by a screen delta moves the view by that delta.
    #[test]
    fn drag_carries_the_viewport_box() {
        let mut state = full_window(100, 100);
        state.session.zoom = 2.0;
        let before = state.viewport_canvas_fraction(200, 200);

        state.pan_by_screen_delta(glam::Vec2::new(20.0, 0.0));

        let after = state.viewport_canvas_fraction(200, 200);
        // 20 screen px at 2x is 0.1 of a 100 px canvas, and dragging the box right moves the
        // visible slice right.
        assert!(
            (after.0 - before.0 - 0.1).abs() < 1e-4,
            "{} -> {}",
            before.0,
            after.0
        );
        assert!((after.2 - before.2 - 0.1).abs() < 1e-4);
        assert!(
            (state.session.pan.x + 20.0).abs() < 1e-4,
            "pan must move opposite the drag"
        );
    }

    /// The thumbnail is rebuilt on content changes only - never on an idle frame, and never
    /// merely because the user panned or zoomed.
    #[test]
    fn idle_frame_rebuilds_nothing() {
        let mut state = full_window(64, 64);
        assert!(
            state.navigator_needs_refresh(),
            "the first frame needs a thumbnail"
        );

        state.note_navigator_refreshed();
        assert!(
            !state.navigator_needs_refresh(),
            "an idle frame must not rebuild"
        );

        state.session.pan = glam::Vec2::new(40.0, 12.0);
        state.session.zoom = 3.0;
        assert!(
            !state.navigator_needs_refresh(),
            "pan and zoom do not change the document"
        );

        state.mark_canvas_dirty();
        assert!(state.navigator_needs_refresh(), "an edit must rebuild");
        state.note_navigator_refreshed();

        state.session.document.width = 128;
        assert!(
            state.navigator_needs_refresh(),
            "a size change must rebuild even without an edit"
        );
    }

    /// Painting and paper changes must invalidate the thumbnail even though neither path calls
    /// `mark_canvas_dirty` explicitly: history generation and the paper state are part of the
    /// freshness key.
    #[test]
    fn navigator_refreshes_on_paint_and_paper_changes() {
        use aurelia_core::history::LayerPixelsDeltaCommand;

        let mut state = AppState::new(32, 32);
        state.note_navigator_refreshed();
        assert!(!state.navigator_needs_refresh());

        state.session.document.background_value = 13;
        assert!(
            state.navigator_needs_refresh(),
            "a paper change must rebuild the thumbnail"
        );
        state.note_navigator_refreshed();
        assert!(!state.navigator_needs_refresh());

        let id = state.session.document.active_layer_id;
        let bytes = state
            .session
            .document
            .active_layer()
            .expect("layer")
            .storage_bytes();
        state
            .session
            .history
            .push(Box::new(LayerPixelsDeltaCommand::new(
                id,
                "paint",
                bytes.clone(),
                bytes,
            )));
        assert!(
            state.navigator_needs_refresh(),
            "a committed edit must rebuild the thumbnail"
        );
    }

    /// Clicking the navigator puts that canvas point at the viewport's midpoint. The midpoint
    /// is `viewport_center`'s origin - it already accounts for asymmetric panels - so the test
    /// resolves the canvas point under it rather than assuming the window centre.
    #[test]
    fn pan_to_canvas_center_accounts_for_the_viewport_offset() {
        let mut state = AppState::new(100, 100);
        state.show_ui_panels = true;
        state.left_panel_w = 40.0;
        state.right_panel_w = 60.0;
        state.header_h = 20.0;
        state.footer_h = 30.0;
        state.session.zoom = 2.0;

        let target = glam::Vec2::new(25.0, 75.0);
        state.pan_to_canvas_center(target);

        let (win_w, win_h) = (400.0_f32, 300.0_f32);
        let viewport_midpoint =
            glam::Vec2::new(win_w * 0.5, win_h * 0.5) + state.viewport_center_offset();
        let doc = glam::Vec2::new(100.0, 100.0);
        let canvas_at_midpoint = (viewport_midpoint - state.viewport_center(win_w, win_h))
            / state.session.zoom
            + doc * 0.5;

        assert!(
            (canvas_at_midpoint - target).length() < 1e-3,
            "expected {target:?} at the viewport midpoint, got {canvas_at_midpoint:?}"
        );
    }
}

#[cfg(test)]
mod discord_presence_defaults {
    use super::AppState;

    #[test]
    fn presence_is_off_and_project_name_is_private_on_first_run() {
        let state = AppState::default();
        assert!(!state.discord_presence);
        assert!(!state.discord_show_project_name);
        assert!(!state.show_discord_presence_dialog);
    }
}

#[cfg(test)]
mod document_format_ui {
    use super::*;

    fn sixteen_bit_state() -> AppState {
        let mut state = AppState::new(4, 4);
        state.session.document = Document::new_with_format(4, 4, PixelFormat::Srgb16);
        state
    }

    #[test]
    fn the_footer_label_reports_the_document_format() {
        let eight = AppState::new(2, 2);
        assert_eq!(eight.document_format_label(), "RGBA8");

        let wide = sixteen_bit_state();
        assert_eq!(wide.document_format_label(), "RGBA16");
    }

    /// The guard still reports rather than silently doing nothing, for any future 8-bit-only
    /// operation, and filters now open on a 16-bit document.
    #[test]
    fn the_eight_bit_guard_still_reports_and_filters_open_on_sixteen_bit() {
        let mut wide = sixteen_bit_state();
        assert!(!wide.require_8bit("Something New"), "the guard must refuse");
        let message = wide.status_message.clone();
        assert!(
            message.contains("8-bit only"),
            "status should explain the refusal: {message}"
        );
        assert!(
            message.contains("16-bit"),
            "status should name the document format: {message}"
        );

        assert!(AppState::new(4, 4).require_8bit("Something New"));

        // Filters are no longer 8-bit only: the modal opens and captures storage bytes, so the
        // preview can restore a 16-bit layer exactly.
        wide.begin_filter_modal(ActiveFilterModal::BrightnessContrast);
        assert!(wide.active_filter_modal == ActiveFilterModal::BrightnessContrast);
        assert_eq!(
            wide.filter_original_pixels
                .as_ref()
                .map(|bytes| bytes.len()),
            Some((4 * 4 * 4 * 2) as usize),
            "the preview buffer must be storage bytes, not an 8-bit view"
        );
    }

    /// Saving and reopening a 16-bit document keeps its native data and its format, through the
    /// same `AppState` entry point the editor uses.
    #[test]
    fn save_and_reopen_preserves_native_sixteen_bit_data() {
        use aurelia_core::layer::LayerBuffer;

        let mut state = sixteen_bit_state();
        let id = state.session.document.active_layer_id;
        let low = aurelia_core::pixel::srgb8_to_srgb16(90);
        let high = low + 128; // off-lattice
        if let Some(layer) = state.session.document.get_layer_mut(id) {
            // 4x4 pixels, four channels each.
            let mut channels = vec![0u16; 4 * 4 * 4];
            for pixel in channels.chunks_exact_mut(4) {
                pixel[0] = high;
                pixel[3] = 65535;
            }
            *layer.buffer_mut() = LayerBuffer::Srgb16(channels);
        }

        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("aurelia-format-ui-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("wide.aur");

        state.save_project_to(&path).expect("save");
        let loaded = aurelia_io::load_project_file(&path).expect("load");

        assert_eq!(
            loaded.pixel_format,
            PixelFormat::Srgb16,
            "format must survive"
        );
        let layer = loaded.get_layer(id).expect("layer");
        assert_eq!(
            layer.format(),
            PixelFormat::Srgb16,
            "storage must stay 16-bit"
        );
        assert_eq!(
            layer.as_srgb16().expect("16-bit")[0],
            high,
            "an off-lattice channel must come back exactly"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
    /// An 8x8 16-bit layer with an opaque, off-lattice 4x4 block inside a transparent border.
    /// The border makes the session's content bounds deterministic.
    fn sixteen_bit_transform_state() -> AppState {
        use aurelia_core::layer::LayerBuffer;
        use aurelia_core::pixel::srgb8_to_srgb16;

        let mut state = AppState::new(8, 8);
        state.session.document = Document::new_with_format(8, 8, PixelFormat::Srgb16);
        let id = state.session.document.active_layer_id;
        let layer = state.session.document.get_layer_mut(id).expect("layer");
        let mut channels = vec![0u16; 8 * 8 * 4];
        for (index, pixel) in channels.chunks_exact_mut(4).enumerate() {
            let x = index as u32 % 8;
            let y = index as u32 / 8;
            if (2..6).contains(&x) && (2..6).contains(&y) {
                pixel[0] = srgb8_to_srgb16(40) + 128; // off-lattice
                pixel[1] = srgb8_to_srgb16(90) + 64;
                pixel[2] = srgb8_to_srgb16(200) + 255;
                pixel[3] = 65535;
            }
        }
        *layer.buffer_mut() = LayerBuffer::Srgb16(channels);
        state
    }

    /// The session now carries the layer's own storage width: begin, preview and commit must
    /// never go through an 8-bit patch or reconstruct the layer.
    #[test]
    fn free_transform_is_native_on_a_sixteen_bit_document() {
        use aurelia_core::transform::TransformPatch;

        let mut wide = sixteen_bit_transform_state();
        wide.begin_transform_session();
        assert!(wide.transform_session.is_active, "{}", wide.status_message);
        assert!(
            matches!(
                wide.transform_session.extracted_patch,
                TransformPatch::Srgb16(_)
            ),
            "a 16-bit layer must produce a 16-bit patch"
        );
        assert_eq!(wide.transform_session.extracted_patch.pixels(), 16);
        assert_eq!(
            wide.active_layer_format(),
            PixelFormat::Srgb16,
            "begin must not convert"
        );
        assert!(
            !wide.status_message.contains("8-bit only"),
            "{}",
            wide.status_message
        );

        wide.transform_session.interpolation = InterpolationMode::Nearest;
        wide.update_transform_preview();
        assert_eq!(
            wide.active_layer_format(),
            PixelFormat::Srgb16,
            "preview must not convert"
        );

        wide.commit_transform_session();
        assert_eq!(
            wide.active_layer_format(),
            PixelFormat::Srgb16,
            "commit must not convert"
        );
        assert!(!wide.transform_session.is_active);
        assert!(
            wide.session
                .document
                .active_layer()
                .and_then(|layer| layer.as_srgb16())
                .is_some_and(|channels| channels.iter().any(|&c| c % 257 != 0)),
            "off-lattice detail must survive the session"
        );
    }

    /// Cancel restores the exact bytes without changing the format, the active layer, either
    /// history stack, or the dirty flag - the five observational invariants.
    #[test]
    fn cancelling_a_sixteen_bit_transform_leaves_observationally_identical_state() {
        use aurelia_core::history::LayerPixelsDeltaCommand;

        let mut wide = sixteen_bit_transform_state();
        let id = wide.session.document.active_layer_id;

        // Two edits, then undo one, so both stack directions are non-empty and have
        // something to lose if cancel pushes or clears anything.
        let base = wide
            .session
            .document
            .active_layer()
            .expect("layer")
            .storage_bytes();
        let mut first = base.clone();
        first[0] ^= 0xFF;
        let mut second = first.clone();
        second[1] ^= 0xFF;
        if let Some(layer) = wide.session.document.get_layer_mut(id) {
            layer.write_storage_bytes(0, &first);
        }
        wide.session
            .history
            .push(Box::new(LayerPixelsDeltaCommand::new(
                id,
                "seed one",
                base,
                first.clone(),
            )));
        if let Some(layer) = wide.session.document.get_layer_mut(id) {
            layer.write_storage_bytes(0, &second);
        }
        wide.session
            .history
            .push(Box::new(LayerPixelsDeltaCommand::new(
                id,
                "seed two",
                first.clone(),
                second,
            )));
        wide.session.history.undo(&mut wide.session.document);

        let bytes = wide
            .session
            .document
            .get_layer(id)
            .expect("layer")
            .storage_bytes();
        let format = wide.session.document.pixel_format;
        let active = wide.session.document.active_layer_id;
        let history_len = wide.session.history.len();
        let can_undo = wide.session.history.can_undo();
        let can_redo = wide.session.history.can_redo();
        let generation = wide.session.history.generation();
        let dirty = wide.is_dirty();
        assert!(
            can_undo && can_redo,
            "the fixture must populate both stacks"
        );

        wide.begin_transform_session();
        assert!(wide.transform_session.is_active);
        wide.transform_session.interpolation = InterpolationMode::Nearest;
        wide.transform_session.transform.translation = Vec2::new(1.5, 0.5);
        wide.update_transform_preview();
        assert_ne!(
            wide.session
                .document
                .get_layer(id)
                .expect("layer")
                .storage_bytes(),
            bytes,
            "the preview must actually alter the layer, or this test proves nothing"
        );

        wide.cancel_transform_session();

        assert_eq!(
            wide.session
                .document
                .get_layer(id)
                .expect("layer")
                .storage_bytes(),
            bytes,
            "cancel must restore the layer's storage bytes exactly"
        );
        assert_eq!(
            wide.session.document.pixel_format, format,
            "cancel must preserve the document format"
        );
        assert_eq!(
            wide.session.document.active_layer_id, active,
            "cancel must preserve the active layer"
        );
        assert_eq!(
            wide.session.history.len(),
            history_len,
            "cancel must not push or drop history"
        );
        assert_eq!(
            wide.session.history.can_undo(),
            can_undo,
            "the undo stack must be untouched"
        );
        assert_eq!(
            wide.session.history.can_redo(),
            can_redo,
            "the redo stack must be untouched"
        );
        assert_eq!(
            wide.session.history.generation(),
            generation,
            "the history generation must not move"
        );
        assert_eq!(
            wide.is_dirty(),
            dirty,
            "a cancelled transform must not imply unsaved work"
        );
        assert!(!wide.transform_session.is_active);
    }

    /// Restoring from the session snapshot, rather than compositing over the previous preview,
    /// makes N previews identical to one. Fractional translation exercises the interpolator.
    #[test]
    fn repeated_sixteen_bit_previews_are_idempotent() {
        let mut wide = sixteen_bit_transform_state();
        wide.begin_transform_session();
        assert!(wide.transform_session.is_active);

        wide.transform_session.interpolation = InterpolationMode::Bilinear;
        wide.transform_session.transform.translation = Vec2::new(1.5, 0.5);
        wide.update_transform_preview();
        let once = wide
            .session
            .document
            .active_layer()
            .expect("layer")
            .storage_bytes();

        for _ in 0..4 {
            wide.update_transform_preview();
        }
        let many = wide
            .session
            .document
            .active_layer()
            .expect("layer")
            .storage_bytes();

        assert_eq!(once, many, "preview must be idempotent, not cumulative");
    }

    /// A 16-bit patch whose border is fully transparent must leave the opaque destination
    /// beneath that border untouched. The border deliberately carries red under zero alpha:
    /// a renderer that reads colour without checking coverage would blacken the edge.
    #[test]
    fn sixteen_bit_transparent_patch_edges_do_not_darken_the_destination() {
        use aurelia_core::layer::LayerBuffer;
        use aurelia_core::transform::{AffineTransform2D, RenderMode, TransformPatch};

        let mut doc = Document::new_with_format(6, 6, PixelFormat::Srgb16);
        let id = doc.active_layer_id;
        if let Some(layer) = doc.get_layer_mut(id) {
            let mut blue = vec![0u16; 6 * 6 * 4];
            for pixel in blue.chunks_exact_mut(4) {
                pixel[2] = 65535;
                pixel[3] = 65535;
            }
            *layer.buffer_mut() = LayerBuffer::Srgb16(blue);
        }

        // Opaque red centre; the border is red with zero alpha, so only coverage decides.
        let mut patch = vec![0u16; 4 * 4 * 4];
        for (index, pixel) in patch.chunks_exact_mut(4).enumerate() {
            let x = index % 4;
            let y = index / 4;
            pixel[0] = 65535;
            if (1..3).contains(&x) && (1..3).contains(&y) {
                pixel[3] = 65535;
            }
        }

        let transform = AffineTransform2D::default();
        if let Some(layer) = doc.get_layer_mut(id) {
            TransformPatch::Srgb16(patch).render_into(
                layer,
                4,
                4,
                Vec2::new(1.0, 1.0),
                InterpolationMode::Nearest,
                RenderMode::Affine(&transform),
            );
        }

        let layer = doc.get_layer(id).expect("layer");
        for (index, pixel) in layer
            .as_srgb16()
            .expect("16-bit")
            .chunks_exact(4)
            .enumerate()
        {
            let x = index % 6;
            let y = index / 6;
            if (1..5).contains(&x) && (1..5).contains(&y) {
                // The patch covers this pixel exactly; its opaque centre is red.
                let centre = (2..4).contains(&x) && (2..4).contains(&y);
                if centre {
                    assert_eq!(pixel[0], 65535, "opaque centre must stay red");
                    assert_eq!(pixel[2], 0, "opaque centre must not keep blue");
                } else {
                    assert_eq!(
                        (pixel[0], pixel[2]),
                        (0, 65535),
                        "the zero-alpha border must not paint pixel ({x}, {y})"
                    );
                }
            } else {
                assert_eq!(
                    (pixel[0], pixel[2]),
                    (0, 65535),
                    "outside the patch stays blue"
                );
            }
        }
    }

    /// Every deformation mode and interpolation mode previews through the native patch
    /// without converting the document.
    #[test]
    fn every_transform_preview_mode_stays_native_at_sixteen_bits() {
        let mut wide = sixteen_bit_transform_state();
        wide.begin_transform_session();
        assert!(wide.transform_session.is_active);

        for mode in [
            TransformMode::Affine,
            TransformMode::PerspectiveQuad,
            TransformMode::MeshGrid,
            TransformMode::ThinPlateSpline,
        ] {
            wide.set_transform_mode(mode);
            for interpolation in [
                InterpolationMode::Nearest,
                InterpolationMode::Bilinear,
                InterpolationMode::Bicubic,
            ] {
                wide.transform_session.interpolation = interpolation;
                wide.update_transform_preview();
                assert_eq!(
                    wide.active_layer_format(),
                    PixelFormat::Srgb16,
                    "{mode:?} with {interpolation:?} must not convert the document"
                );
            }
        }
    }

    /// Selection fill/stroke remain native and must not be refused on a 16-bit document.
    #[test]
    fn selection_fill_works_on_a_sixteen_bit_document() {
        let mut wide = sixteen_bit_state();
        wide.selection = Some(aurelia_core::selection::SelectionMask::from_mask_vec(
            4,
            4,
            vec![255u8; 16],
        ));
        wide.fill_selection_active_layer();
        assert!(
            !wide.status_message.contains("8-bit only"),
            "selection fill must work on a 16-bit document: {}",
            wide.status_message
        );
        let layer = wide.session.document.active_layer().expect("layer");
        assert_eq!(
            layer.format(),
            PixelFormat::Srgb16,
            "format preserved by fill"
        );
    }
}

#[cfg(test)]
mod preferences_dialog {
    use super::{AppState, PreferencesDraft, AUTOSAVE_INTERVAL_RANGE, UNDO_BUDGET_MB_RANGE};
    use aurelia_core::color::ThemeMode;

    #[test]
    fn preferences_round_trip_through_the_file_format() {
        let mut source = AppState::new(8, 8);
        source.autosave_enabled = false;
        source.autosave_interval_secs = 45;
        source.undo_budget_mb = 64;
        source.jpeg_quality = 77;
        source.session.document.theme = ThemeMode::Ember;
        source.tenbit_enabled = true;
        source.left_panel_locked = true;
        source.recent_files = vec![std::path::PathBuf::from("C:/work/a.aur")];
        let text = source.preferences_text();

        let mut loaded = AppState::new(8, 8);
        loaded.apply_preferences_text(&text);
        assert!(!loaded.autosave_enabled);
        assert_eq!(loaded.autosave_interval_secs, 45);
        assert_eq!(loaded.undo_budget_mb, 64);
        assert_eq!(loaded.jpeg_quality, 77);
        assert_eq!(loaded.session.document.theme, ThemeMode::Ember);
        assert!(loaded.tenbit_enabled);
        assert!(loaded.left_panel_locked);
        assert_eq!(loaded.recent_files.len(), 1);
        assert_eq!(
            loaded.session.history.max_bytes(),
            64 * 1024 * 1024,
            "loading the budget must apply it to the live history stack"
        );

        // Writing what was loaded reproduces the same file, so a restart is lossless.
        assert_eq!(loaded.preferences_text(), text);
    }

    #[test]
    fn missing_keys_keep_defaults_and_out_of_range_values_are_clamped() {
        let defaults = AppState::new(8, 8);
        let mut loaded = AppState::new(8, 8);
        loaded.apply_preferences_text(
            "autosave_interval=1\nundo_budget_mb=999999\njpeg_quality=0\ntheme=bogus\nnot_a_key=7\n",
        );
        assert_eq!(loaded.autosave_interval_secs, AUTOSAVE_INTERVAL_RANGE.0);
        assert_eq!(loaded.undo_budget_mb, UNDO_BUDGET_MB_RANGE.1);
        assert_eq!(loaded.jpeg_quality, 1);
        assert_eq!(loaded.session.document.theme, ThemeMode::Dawn);
        assert!(
            !loaded.tenbit_enabled,
            "10-bit presentation must default off"
        );
        assert_eq!(
            loaded.autosave_enabled, defaults.autosave_enabled,
            "a missing key must not flip an unrelated setting"
        );
    }

    #[test]
    fn invalid_drafts_are_rejected_before_anything_changes() {
        let mut state = AppState::new(8, 8);
        let interval = state.autosave_interval_secs;
        state.preferences_draft = PreferencesDraft {
            autosave_interval_secs: 1,
            ..PreferencesDraft::default()
        };
        assert!(state.preferences_draft.validate().is_err());
        assert!(
            state.apply_preferences().is_err(),
            "invalid draft must not be applied"
        );
        assert_eq!(state.autosave_interval_secs, interval);

        for (draft, field) in [
            (
                PreferencesDraft {
                    undo_budget_mb: 0,
                    ..PreferencesDraft::default()
                },
                "undo budget",
            ),
            (
                PreferencesDraft {
                    jpeg_quality: 0,
                    ..PreferencesDraft::default()
                },
                "jpeg quality",
            ),
        ] {
            let error = draft.validate().expect_err(field);
            assert!(error.to_lowercase().contains(field), "{error}");
        }
        assert!(PreferencesDraft::default().validate().is_ok());
    }

    #[test]
    fn applying_a_draft_updates_bound_controls_and_leaves_others_alone() {
        let mut state = AppState::new(8, 8);
        state.left_panel_locked = true;
        state.preferences_draft = PreferencesDraft {
            autosave_enabled: false,
            autosave_interval_secs: 30,
            undo_budget_mb: 32,
            jpeg_quality: 55,
            theme: ThemeMode::Dusk,
            tenbit_enabled: true,
        };
        state.apply_preferences_values();

        assert!(!state.autosave_enabled);
        assert_eq!(state.autosave_interval_secs, 30);
        assert_eq!(state.undo_budget_mb, 32);
        assert_eq!(state.session.history.max_bytes(), 32 * 1024 * 1024);
        assert_eq!(state.jpeg_quality, 55);
        assert_eq!(state.session.document.theme, ThemeMode::Dusk);
        assert!(state.tenbit_enabled);
        assert!(
            state.left_panel_locked,
            "unrelated persisted settings must survive"
        );
    }

    #[test]
    fn opening_the_dialog_copies_the_effective_settings() {
        let mut state = AppState::new(8, 8);
        state.autosave_interval_secs = 90;
        state.undo_budget_mb = 128;
        state.jpeg_quality = 61;
        state.session.document.theme = ThemeMode::Ember;
        state.open_preferences();
        assert!(state.show_preferences_dialog);
        assert!(state.preferences_error.is_none());
        assert_eq!(
            state.preferences_draft,
            PreferencesDraft {
                autosave_enabled: state.autosave_enabled,
                autosave_interval_secs: 90,
                undo_budget_mb: 128,
                jpeg_quality: 61,
                theme: ThemeMode::Ember,
                tenbit_enabled: false,
            }
        );
    }
}

#[cfg(test)]
mod selection_modes {
    use super::{AppState, SelectionCombineMode, SelectionMask};

    fn rect(x0: f32, y0: f32, x1: f32, y1: f32) -> SelectionMask {
        SelectionMask::from_rect(16, 16, glam::Vec2::new(x0, y0), glam::Vec2::new(x1, y1))
    }

    fn state() -> AppState {
        AppState::new(16, 16)
    }

    #[test]
    fn modifiers_override_the_sticky_mode_for_one_gesture() {
        let mut s = state();
        s.selection_mode = SelectionCombineMode::Replace;
        assert_eq!(
            s.effective_selection_mode(false, false),
            SelectionCombineMode::Replace
        );
        assert_eq!(
            s.effective_selection_mode(true, false),
            SelectionCombineMode::Union
        );
        assert_eq!(
            s.effective_selection_mode(false, true),
            SelectionCombineMode::Subtract
        );
        assert_eq!(
            s.effective_selection_mode(true, true),
            SelectionCombineMode::Intersect
        );
        s.selection_mode = SelectionCombineMode::Intersect;
        assert_eq!(
            s.effective_selection_mode(false, false),
            SelectionCombineMode::Intersect
        );
    }

    #[test]
    fn committed_modes_change_the_selection_the_way_the_core_does() {
        let mut s = state();
        s.commit_selection(rect(0.0, 0.0, 8.0, 8.0), SelectionCombineMode::Replace);
        assert!(s.selection.is_some());

        s.commit_selection(rect(8.0, 0.0, 16.0, 8.0), SelectionCombineMode::Union);
        let union = s.selection.clone().expect("union");
        assert_eq!(
            union.mask.iter().filter(|&&v| v > 0).count(),
            16 * 8,
            "two halves make a full band"
        );

        s.commit_selection(rect(8.0, 0.0, 16.0, 8.0), SelectionCombineMode::Subtract);
        let subtracted = s.selection.clone().expect("subtracted");
        assert_eq!(subtracted.mask.iter().filter(|&&v| v > 0).count(), 8 * 8);

        s.commit_selection(rect(0.0, 0.0, 4.0, 4.0), SelectionCombineMode::Intersect);
        let intersected = s.selection.clone().expect("intersected");
        assert_eq!(intersected.mask.iter().filter(|&&v| v > 0).count(), 4 * 4);
    }

    #[test]
    fn subtract_everything_clears_the_selection_and_is_undoable() {
        let mut s = state();
        s.commit_selection(rect(0.0, 0.0, 8.0, 8.0), SelectionCombineMode::Replace);
        let before = s.selection.clone().expect("initial selection");
        s.commit_selection(rect(0.0, 0.0, 16.0, 16.0), SelectionCombineMode::Subtract);
        assert!(
            s.selection.is_none(),
            "an empty result must clear the selection"
        );

        assert_eq!(s.undo_action(), Some("Selection"));
        let restored = s.selection.clone().expect("undo restores the mask");
        assert!(restored.same_coverage(&before));

        assert_eq!(s.redo_action(), Some("Selection"));
        assert!(s.selection.is_none(), "redo re-applies the subtraction");
    }

    #[test]
    fn a_no_op_commit_records_no_history_entry() {
        let mut s = state();
        s.commit_selection(rect(0.0, 0.0, 8.0, 8.0), SelectionCombineMode::Replace);
        let depth = s.selection_undo.len();
        s.commit_selection(rect(0.0, 0.0, 8.0, 8.0), SelectionCombineMode::Union);
        assert_eq!(
            s.selection_undo.len(),
            depth,
            "unchanged coverage must not add an undo step"
        );
    }

    #[test]
    fn document_undo_takes_over_when_a_document_edit_is_newer() {
        use aurelia_core::history::Command;

        #[derive(Debug)]
        struct Noop;
        impl Command for Noop {
            fn name(&self) -> &'static str {
                "Noop"
            }
            fn undo(&mut self, _doc: &mut aurelia_core::document::Document) {}
            fn redo(&mut self, _doc: &mut aurelia_core::document::Document) {}
        }

        let mut s = state();
        s.commit_selection(rect(0.0, 0.0, 4.0, 4.0), SelectionCombineMode::Replace);
        s.session.history.push(Box::new(Noop));

        // The document edit is newer, so the first undo must go to the document, not the mask.
        assert_eq!(s.undo_action(), Some("Noop"));
        assert!(
            s.selection.is_some(),
            "the selection edit is not undone by a document undo"
        );
    }
}

#[cfg(test)]
mod mask_editing {
    use super::AppState;
    use aurelia_core::layer::PixelFormat;

    fn state_with_mask(format: PixelFormat) -> AppState {
        let mut state = AppState::new(8, 8);
        if format == PixelFormat::Srgb16 {
            let id = state.session.document.active_layer_id;
            if let Some(layer) = state.session.document.get_layer_mut(id) {
                layer.convert_format(PixelFormat::Srgb16);
            }
        }
        let id = state.session.document.active_layer_id;
        state.session.document.add_layer_mask(id, None);
        state
    }

    #[test]
    fn stroke_paints_mask_alpha_without_touching_pixels() {
        for format in [PixelFormat::Srgb8, PixelFormat::Srgb16] {
            let mut state = state_with_mask(format);
            let id = state.session.document.active_layer_id;
            let pixels_before = state
                .session
                .document
                .get_layer(id)
                .expect("layer")
                .storage_bytes();
            state.mask_editing = true;

            state.paint_mask_dab(glam::Vec2::new(4.0, 4.0));
            state.paint_mask_segment(glam::Vec2::new(2.0, 6.0), glam::Vec2::new(6.0, 6.0));

            let layer = state.session.document.get_layer(id).expect("layer");
            assert_eq!(
                layer.format(),
                format,
                "mask painting must preserve storage format"
            );
            assert_eq!(
                layer.storage_bytes(),
                pixels_before,
                "pixels must not be touched"
            );
            let mask = layer.mask.as_ref().expect("mask");
            assert_ne!(
                mask.pixels,
                vec![255u8; 64],
                "the stroke must change the mask"
            );
        }
    }

    #[test]
    fn toggle_refuses_without_a_mask_and_accepts_with_one() {
        let mut state = AppState::new(8, 8);
        state.toggle_mask_editing();
        assert!(!state.mask_editing, "no mask, nothing to edit");
        assert!(state.status_message.contains("Add a layer mask"));

        let id = state.session.document.active_layer_id;
        state.session.document.add_layer_mask(id, None);
        state.toggle_mask_editing();
        assert!(state.mask_editing);
        state.toggle_mask_editing();
        assert!(!state.mask_editing);
    }

    #[test]
    fn eraser_conceals_even_with_a_white_primary_colour() {
        let mut state = state_with_mask(PixelFormat::Srgb8);
        state.brush.primary_color = aurelia_core::color::Color::WHITE;
        state.brush.tool = aurelia_core::brush::ToolType::Eraser;
        state.mask_editing = true;
        state.paint_mask_dab(glam::Vec2::new(4.0, 4.0));
        let mask = state
            .session
            .document
            .active_layer()
            .and_then(|layer| layer.mask.as_ref())
            .expect("mask");
        assert_eq!(mask.alpha_at(4, 4), 0, "the eraser always conceals");
    }
}

#[cfg(test)]
mod ruler_snapping {
    use super::{AppState, StraightRuler};
    use glam::Vec2;

    fn diagonal() -> StraightRuler {
        // A 45 degree ruler from (0,0) to (100,100); the line is y = x.
        StraightRuler {
            origin: Vec2::ZERO,
            angle_rad: std::f32::consts::FRAC_PI_4,
            length: 141.42,
        }
    }

    #[test]
    fn distance_and_projection_follow_the_angled_centerline() {
        let ruler = diagonal();
        let point = Vec2::new(20.0, 0.0);
        let expected = 20.0 / 2.0_f32.sqrt();
        assert!((ruler.distance_to_line(point) - expected).abs() < 0.01);
        let projected = ruler.constrain(point);
        assert!(
            (projected.x - projected.y).abs() < 0.01,
            "projection lands on y = x"
        );
        assert!(ruler.covers_projection(point));
        // Past the far endpoint the projection clamps, but the line distance is unchanged.
        let beyond = Vec2::new(200.0, 200.0);
        assert!(!ruler.covers_projection(beyond));
        assert!(ruler.distance_to_line(beyond) < 0.01);
    }

    #[test]
    fn guide_intersections_are_exact_points_on_the_span_only() {
        let ruler = diagonal();
        let points = ruler.axis_intersections(&[25.0, -10.0], &[60.0, 500.0]);
        assert_eq!(
            points.len(),
            2,
            "one vertical and one horizontal intersect the span"
        );
        assert!((points[0].x - 25.0).abs() < 0.01 && (points[0].y - 25.0).abs() < 0.01);
        assert!((points[1].x - 60.0).abs() < 0.01 && (points[1].y - 60.0).abs() < 0.01);

        // A horizontal ruler has no vertical-crossing t value problem, but must still exclude
        // guides outside its length.
        let horizontal = StraightRuler {
            origin: Vec2::new(10.0, 50.0),
            angle_rad: 0.0,
            length: 30.0,
        };
        let hits = horizontal.axis_intersections(&[20.0, 39.0, 60.0], &[50.0, 10.0]);
        assert_eq!(hits.len(), 2, "x=20 and x=39 are on the span; x=60 is not");
        assert!(hits.iter().all(|p| (p.y - 50.0).abs() < 0.01));
    }

    #[test]
    fn presets_create_and_apply_without_toggling_off() {
        let mut state = AppState::new(64, 64);
        assert!(state.straight_ruler.is_none());
        state.apply_ruler_preset(45.0);
        let ruler = state.straight_ruler.expect("preset creates a ruler");
        assert!((ruler.angle_rad.to_degrees() - 45.0).abs() < 0.01);

        // Re-applying the same preset must keep it, not remove it.
        state.apply_ruler_preset(45.0);
        assert!(state.straight_ruler.is_some());
        assert!(
            (state
                .straight_ruler
                .expect("still there")
                .angle_rad
                .to_degrees()
                - 45.0)
                .abs()
                < 0.01
        );

        state.apply_ruler_preset(90.0);
        assert!((state.straight_ruler.expect("ruler").angle_rad.to_degrees() - 90.0).abs() < 0.01);
    }
}

#[cfg(test)]
mod dpi_transitions {
    use super::AppState;
    use glam::Vec2;

    fn close(a: f32, b: f32) -> bool {
        (a - b).abs() <= 0.005
    }

    /// A monitor change rescales the window, so the same canvas region must stay framed. Zoom
    /// and pan are physical pixels and have to follow the DPI ratio with the window.
    #[test]
    fn dpi_change_preserves_the_framed_canvas_region() {
        let mut state = AppState::new(1600, 1200);
        state.show_ui_panels = false;
        state.session.zoom = 1.75;
        state.session.pan = Vec2::new(84.0, -37.0);

        let before = state.viewport_canvas_fraction(1000, 800);
        state.apply_dpi_scale(1.0, 1.5);
        let after = state.viewport_canvas_fraction(1500, 1200);

        assert!(close(before.0, after.0), "{before:?} vs {after:?}");
        assert!(close(before.1, after.1), "{before:?} vs {after:?}");
        assert!(close(before.2, after.2), "{before:?} vs {after:?}");
        assert!(close(before.3, after.3), "{before:?} vs {after:?}");
        assert!(close(state.session.zoom, 1.75 * 1.5));
        assert!(close(state.session.pan.x, 84.0 * 1.5));
    }

    /// Panels are measured in physical pixels too, and the navigator must stop presenting an
    /// old-resolution texture after the transition.
    #[test]
    fn dpi_change_scales_panels_and_invalidates_the_navigator_texture() {
        let mut state = AppState::new(800, 600);
        state.left_panel_w = 268.0;
        state.right_panel_w = 324.0;
        state.header_h = 38.0;
        state.footer_h = 30.0;
        state.ui_ppp = 1.0;
        state.note_navigator_refreshed();
        assert!(!state.navigator_needs_refresh());

        let before_width = state.navigator_target_width();
        state.apply_dpi_scale(1.0, 2.0);
        assert!(close(state.left_panel_w, 536.0));
        assert!(close(state.right_panel_w, 648.0));
        assert!(close(state.header_h, 76.0));
        assert!(close(state.footer_h, 60.0));
        assert_eq!(state.ui_ppp, 2.0);
        assert!(
            state.navigator_target_width() > before_width,
            "a 200% monitor must rebuild the preview at a higher resolution"
        );
        assert!(
            state.navigator_needs_refresh(),
            "the old texture is invalid at the new DPI"
        );

        state.note_navigator_refreshed();
        assert!(!state.navigator_needs_refresh());
    }

    /// Moving back and forth must not accumulate drift: two inverse transitions return the
    /// original framing and panel metrics.
    #[test]
    fn dpi_round_trip_returns_to_the_original_view() {
        let mut state = AppState::new(900, 700);
        state.show_ui_panels = false;
        state.session.zoom = 0.8;
        state.session.pan = Vec2::new(-12.0, 40.0);

        state.apply_dpi_scale(1.0, 1.25);
        state.apply_dpi_scale(1.25, 1.0);
        assert!(
            close(state.session.zoom, 0.8),
            "zoom drifted to {}",
            state.session.zoom
        );
        assert!(close(state.session.pan.x, -12.0) && close(state.session.pan.y, 40.0));
    }

    /// A no-op transition (same scale) must not run the ratio maths at all.
    #[test]
    fn same_scale_is_a_no_op() {
        let mut state = AppState::new(100, 100);
        state.session.zoom = 2.0;
        state.session.pan = Vec2::new(3.0, 4.0);
        state.apply_dpi_scale(1.5, 1.5);
        assert_eq!(state.session.zoom, 2.0);
        assert_eq!(state.session.pan, Vec2::new(3.0, 4.0));
    }
}

#[cfg(test)]
mod clipboard_actions {
    use super::AppState;
    use aurelia_core::layer::PixelFormat;
    use glam::Vec2;

    fn doc_with_pattern(format: PixelFormat) -> AppState {
        let mut state = AppState::new(8, 8);
        let id = state.session.document.active_layer_id;
        if format == PixelFormat::Srgb16 {
            if let Some(layer) = state.session.document.get_layer_mut(id) {
                layer.convert_format(PixelFormat::Srgb16);
            }
        }
        if let Some(layer) = state.session.document.get_layer_mut(id) {
            match layer.buffer_mut() {
                aurelia_core::layer::LayerBuffer::Srgb8(px) => {
                    for (i, p) in px.chunks_exact_mut(4).enumerate() {
                        p[0] = (i * 3) as u8;
                        p[1] = (i * 5) as u8;
                        p[2] = 7;
                        p[3] = 255;
                    }
                }
                aurelia_core::layer::LayerBuffer::Srgb16(px) => {
                    for (i, p) in px.chunks_exact_mut(4).enumerate() {
                        p[0] = (i as u16).wrapping_mul(4099);
                        p[1] = 1234;
                        p[2] = 65535;
                        p[3] = 65535;
                    }
                }
            }
        }
        state
    }

    #[test]
    fn copy_and_paste_preserve_16_bit_bytes_and_are_undoable() {
        let mut state = doc_with_pattern(PixelFormat::Srgb16);
        state.selection = Some(aurelia_core::selection::SelectionMask::from_rect(
            8,
            8,
            Vec2::new(2.0, 2.0),
            Vec2::new(6.0, 6.0),
        ));
        assert!(state.copy_active_layer());
        let clip = state.clipboard.clone().expect("clipboard");
        assert_eq!(clip.format, PixelFormat::Srgb16);
        assert_eq!((clip.width, clip.height), (4, 4));

        let source = state
            .session
            .document
            .active_layer()
            .expect("layer")
            .as_srgb16()
            .expect("16-bit")
            .to_vec();
        assert!(state.paste_clipboard());
        assert_eq!(
            state.session.document.layers.len(),
            2,
            "paste adds one layer"
        );
        let pasted = state
            .session
            .document
            .active_layer()
            .expect("pasted")
            .as_srgb16()
            .expect("16-bit");
        // The pasted region starts at the copied origin (2,2) in canvas space.
        let at = ((2 * 8 + 2) * 4) as usize;
        assert_eq!(&pasted[at..at + 4], &source[at..at + 4]);
        assert_eq!(
            state
                .session
                .document
                .active_layer()
                .expect("pasted")
                .format(),
            PixelFormat::Srgb16
        );

        state.undo_action();
        assert_eq!(
            state.session.document.layers.len(),
            1,
            "undo removes the pasted layer"
        );
        state.redo_action();
        assert_eq!(
            state.session.document.layers.len(),
            2,
            "redo restores the pasted layer"
        );
    }

    #[test]
    fn cut_clears_only_the_selection_and_undo_restores_it() {
        let mut state = doc_with_pattern(PixelFormat::Srgb8);
        state.selection = Some(aurelia_core::selection::SelectionMask::from_rect(
            8,
            8,
            Vec2::new(0.0, 0.0),
            Vec2::new(4.0, 4.0),
        ));
        let before = state
            .session
            .document
            .active_layer()
            .expect("layer")
            .storage_bytes();
        assert!(state.cut_active_layer());
        let after = state
            .session
            .document
            .active_layer()
            .expect("layer")
            .as_srgb8()
            .expect("8-bit")
            .to_vec();
        assert_eq!(after[3], 0, "cut pixel becomes transparent");
        let outside = (7 * 4) as usize;
        assert_eq!(
            after[outside + 3],
            255,
            "outside the selection is untouched"
        );
        assert_eq!(state.session.history.len(), 1, "cut is one undo step");

        state.undo_action();
        assert_eq!(
            state
                .session
                .document
                .active_layer()
                .expect("layer")
                .storage_bytes(),
            before
        );
    }

    #[test]
    fn copy_merged_applies_the_selection_as_a_mask() {
        let mut state = doc_with_pattern(PixelFormat::Srgb8);
        state.selection = Some(aurelia_core::selection::SelectionMask::from_rect(
            8,
            8,
            Vec2::new(2.0, 2.0),
            Vec2::new(6.0, 6.0),
        ));
        state.copy_merged();
        let clip = state.clipboard.clone().expect("clipboard");
        assert_eq!((clip.width, clip.height), (4, 4));
        // Fully selected interior stays opaque in the payload.
        if let aurelia_core::layer::LayerBuffer::Srgb8(px) = &clip.pixels {
            assert_eq!(px[3], 255);
        } else {
            panic!("merged copy is 8-bit");
        }
    }

    #[test]
    fn external_paste_centres_and_adds_a_layer() {
        let mut state = AppState::new(16, 16);
        let mut rgba = vec![200u8; 4 * 4 * 4];
        for px in rgba.chunks_exact_mut(4) {
            px[3] = 255;
        }
        assert!(state.paste_external_image(4, 4, &rgba));
        assert_eq!(state.session.document.layers.len(), 2);
        let layer = state.session.document.active_layer().expect("layer");
        let centre = ((8 * 16 + 8) * 4) as usize;
        let pixels = layer.as_srgb8().expect("8-bit");
        assert_eq!(pixels[centre], 200);
        assert_eq!(pixels[centre + 3], 255);
    }
}

#[cfg(test)]
mod layer_styles_ui {
    use super::AppState;
    use aurelia_core::layer_style::{DropShadowStyle, StrokeStyle};

    #[test]
    fn one_gesture_is_one_undo_step_and_undo_restores_the_stack() {
        let mut state = AppState::new(16, 16);
        let id = state.session.document.active_layer_id;
        assert!(state
            .session
            .document
            .get_layer(id)
            .expect("layer")
            .styles
            .is_empty());
        let depth = state.session.history.len();

        state.begin_layer_style_edit(id);
        state
            .session
            .document
            .get_layer_mut(id)
            .expect("layer")
            .styles
            .stroke = Some(StrokeStyle::default());
        state.begin_layer_style_edit(id); // joining the same gesture must not reset the baseline
        state
            .session
            .document
            .get_layer_mut(id)
            .expect("layer")
            .styles
            .drop_shadow = Some(DropShadowStyle::default());
        state.finish_layer_style_edit();

        assert_eq!(
            state.session.history.len(),
            depth + 1,
            "the whole gesture is one history step"
        );
        assert!(state
            .session
            .document
            .get_layer(id)
            .expect("layer")
            .styles
            .stroke
            .is_some());
        assert!(state
            .session
            .document
            .get_layer(id)
            .expect("layer")
            .styles
            .drop_shadow
            .is_some());

        state.undo_action();
        assert!(
            state
                .session
                .document
                .get_layer(id)
                .expect("layer")
                .styles
                .is_empty(),
            "undo restores the pre-gesture style stack"
        );
        state.redo_action();
        assert!(state
            .session
            .document
            .get_layer(id)
            .expect("layer")
            .styles
            .stroke
            .is_some());
    }

    #[test]
    fn a_gesture_that_changes_nothing_records_nothing() {
        let mut state = AppState::new(8, 8);
        let id = state.session.document.active_layer_id;
        let depth = state.session.history.len();
        state.begin_layer_style_edit(id);
        state.finish_layer_style_edit();
        assert_eq!(state.session.history.len(), depth);
    }
}

#[cfg(test)]
mod layer_style_transactions {
    use super::AppState;
    use aurelia_core::layer_style::StrokeStyle;

    fn state_with_two_layers() -> (AppState, u64, u64) {
        let mut state = AppState::new(16, 16);
        let first = state.session.document.active_layer_id;
        let second = state.session.document.add_layer(Some("Second".into()));
        (state, first, second)
    }

    /// A live style mutation must mark the document dirty even before the gesture ends, or a
    /// close during the gesture loses the edit without an unsaved prompt.
    #[test]
    fn an_open_style_gesture_is_dirty() {
        let (mut state, first, _) = state_with_two_layers();
        state.mark_saved();
        assert!(!state.is_dirty());
        state.begin_layer_style_edit(first);
        assert!(
            state.is_dirty(),
            "starting a style gesture modifies the document"
        );
        state
            .session
            .document
            .get_layer_mut(first)
            .expect("layer")
            .styles
            .stroke = Some(StrokeStyle::default());
        state.finish_layer_style_edit();
        assert!(state.is_dirty());
    }

    /// Switching layers must commit the previous gesture, not abandon it.
    #[test]
    fn switching_layers_commits_the_previous_gesture() {
        let (mut state, first, second) = state_with_two_layers();
        let baseline = state.session.history.len();
        state.begin_layer_style_edit(first);
        state
            .session
            .document
            .get_layer_mut(first)
            .expect("layer")
            .styles
            .stroke = Some(StrokeStyle::default());
        state.begin_layer_style_edit(second);
        assert_eq!(
            state.session.history.len(),
            baseline + 1,
            "first gesture is committed"
        );
        assert_eq!(
            state
                .session
                .history
                .undo_entries()
                .last()
                .map(|entry| entry.label),
            Some("Layer Style")
        );
        assert!(state
            .session
            .document
            .get_layer(first)
            .expect("layer")
            .styles
            .stroke
            .is_some());
        state.finish_layer_style_edit();
    }

    /// Saving resolves the pending gesture before the saved generation is captured, so a save
    /// followed by no further edit is not immediately dirty again.
    #[test]
    fn saving_resolves_the_pending_gesture() {
        let (mut state, first, _) = state_with_two_layers();
        state.begin_layer_style_edit(first);
        state
            .session
            .document
            .get_layer_mut(first)
            .expect("layer")
            .styles
            .stroke = Some(StrokeStyle::default());
        let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("aurelia-style-save-{}.aur", std::process::id()));
        state.save_project_to(&path).expect("save");
        let _ = std::fs::remove_file(&path);
        assert!(state.style_edit.is_none(), "save commits the open gesture");
        assert!(
            !state.is_dirty(),
            "the just-saved document must not be dirty"
        );
        let entries = state.session.history.undo_entries();
        assert_eq!(entries.last().map(|entry| entry.label), Some("Layer Style"));
    }
}

#[cfg(test)]
mod autosave_paths {
    use super::{snapshots_in, AppState};
    use std::path::Path;

    #[test]
    fn same_stem_in_different_folders_gets_different_snapshots() {
        let mut state = AppState::new(8, 8);
        state.session.document_path = Some("C:/Art/poster.aur".into());
        let first = state.autosave_path();
        state.session.document_path = Some("D:/Archive/poster.aur".into());
        let second = state.autosave_path();
        assert_ne!(first, second, "same stem must not share a recovery file");
        assert!(first
            .file_name()
            .unwrap()
            .to_string_lossy()
            .ends_with("-autosave.aur"));

        // Windows paths are case-insensitive: the same file must map to the same snapshot.
        state.session.document_path = Some("C:/ART/POSTER.AUR".into());
        assert_eq!(first, state.autosave_path());
    }

    #[test]
    fn untitled_has_a_stable_snapshot_and_scanning_ignores_other_files() {
        let state = AppState::new(8, 8);
        let untitled = state.autosave_path();
        assert_eq!(untitled, state.autosave_path());

        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("aurelia-autosave-scan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        let snapshot = dir.join("poster-0123456789abcdef-autosave.aur");
        std::fs::write(&snapshot, b"snapshot").expect("write");
        std::fs::write(dir.join("poster.aur"), b"project").expect("write");
        std::fs::write(dir.join("notes.txt"), b"notes").expect("write");

        let found = snapshots_in(&dir);
        assert_eq!(found, vec![snapshot]);
        assert!(snapshots_in(Path::new("Z:/definitely/missing")).is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod copy_merged_16bit {
    use super::AppState;
    use aurelia_core::document::Document;
    use aurelia_core::layer::{LayerBuffer, PixelFormat};

    #[test]
    fn copy_merged_keeps_sub_lattice_values() {
        let mut doc = Document::new_with_format(4, 4, PixelFormat::Srgb16);
        doc.is_transparent = true;
        let id = doc.active_layer_id;
        {
            let pixels = doc
                .get_layer_mut(id)
                .expect("layer")
                .as_srgb16_mut()
                .expect("16-bit");
            let at = (1 * 4 + 1) * 4;
            pixels[at] = 300; // deliberately not a multiple of 257
            pixels[at + 1] = 1000;
            pixels[at + 2] = 40000;
            pixels[at + 3] = 65535;
        }
        let mut state = AppState::new(4, 4);
        state.session.document = doc;
        state.copy_merged();

        let image = state.clipboard.as_ref().expect("clipboard");
        assert_eq!(image.format, PixelFormat::Srgb16);
        let LayerBuffer::Srgb16(channels) = &image.pixels else {
            panic!("Copy Merged must keep 16-bit storage");
        };
        let at = (1 * 4 + 1) * 4;
        assert_eq!(&channels[at..at + 4], &[300, 1000, 40000, 65535]);
        assert!(
            channels.iter().any(|&v| v % 257 != 0),
            "sub-lattice survives"
        );
    }
}

#[cfg(test)]
mod clipboard_16bit_round_trip {
    use super::AppState;
    use aurelia_core::document::Document;
    use aurelia_core::layer::{LayerBuffer, PixelFormat};

    fn sixteen_bit_state() -> AppState {
        let mut doc = Document::new_with_format(6, 6, PixelFormat::Srgb16);
        doc.is_transparent = true;
        let id = doc.active_layer_id;
        {
            let pixels = doc
                .get_layer_mut(id)
                .expect("layer")
                .as_srgb16_mut()
                .expect("16-bit");
            let at = (2 * 6 + 3) * 4;
            pixels[at] = 301;
            pixels[at + 1] = 1001;
            pixels[at + 2] = 40001;
            pixels[at + 3] = 65535;
        }
        let mut state = AppState::new(6, 6);
        state.session.document = doc;
        state
    }

    #[test]
    fn copy_and_paste_keep_sub_lattice_values() {
        let mut state = sixteen_bit_state();
        assert!(state.copy_active_layer());
        assert!(state.paste_clipboard());
        let pasted = state.session.document.active_layer().expect("pasted layer");
        assert_eq!(pasted.format(), PixelFormat::Srgb16);
        let pixels = pasted.as_srgb16().expect("16-bit");
        let at = (2 * 6 + 3) * 4;
        assert_eq!(&pixels[at..at + 4], &[301, 1001, 40001, 65535]);
    }

    #[test]
    fn copy_merged_in_a_mixed_document_uses_16bit() {
        let mut doc = Document::new_with_format(4, 4, PixelFormat::Srgb16);
        doc.is_transparent = true;
        let id = doc.add_layer(Some("Eight".into()));
        doc.get_layer_mut(id)
            .expect("layer")
            .convert_format(PixelFormat::Srgb8);
        let mut state = AppState::new(4, 4);
        state.session.document = doc;
        state.copy_merged();
        let image = state.clipboard.as_ref().expect("clipboard");
        assert_eq!(image.format, PixelFormat::Srgb16);
        assert!(matches!(image.pixels, LayerBuffer::Srgb16(_)));
    }
}

#[cfg(test)]
mod text_tool_lifecycle {
    use super::AppState;
    use glam::Vec2;

    #[test]
    fn a_new_text_layer_starts_empty() {
        let mut state = AppState::new(64, 64);
        let id = state.create_text_layer_at(Vec2::new(8.0, 8.0), None);
        let config = state
            .session
            .document
            .get_layer(id)
            .and_then(|layer| layer.text.as_ref())
            .expect("text config");
        assert!(
            config.content.is_empty(),
            "a stray click must not create visible text"
        );
        assert_eq!(state.active_text_layer_id, Some(id));
    }

    #[test]
    fn committing_an_empty_text_layer_discards_it() {
        let mut state = AppState::new(64, 64);
        let before = state.session.document.layers.len();
        state.create_text_layer_at(Vec2::new(8.0, 8.0), None);
        assert_eq!(state.session.document.layers.len(), before + 1);
        state.commit_active_text();
        assert_eq!(
            state.session.document.layers.len(),
            before,
            "empty type layer is dropped"
        );
        assert_eq!(state.active_text_layer_id, None);
    }

    #[test]
    fn committing_a_filled_text_layer_keeps_it() {
        let mut state = AppState::new(64, 64);
        let id = state.create_text_layer_at(Vec2::new(8.0, 8.0), None);
        state.text.content = "Hello".to_string();
        state.sync_active_text_layer();
        let before = state.session.document.layers.len();
        state.commit_active_text();
        assert_eq!(
            state.session.document.layers.len(),
            before,
            "typed text survives"
        );
        assert_eq!(state.active_text_layer_id, None);
        assert_eq!(
            state
                .session
                .document
                .get_layer(id)
                .map(|l| l.text.is_some()),
            Some(true)
        );
    }
}

/// Layer operations that keep the history stack and the dirty flag honest.
///
/// Structural edits (delete, duplicate, add) and panel toggles (visibility, blend, mask,
/// folder membership) used to mutate the document directly: they were invisible to
/// `is_dirty()`, so closing the window after deleting a layer never prompted, and undo could
/// not restore what was deleted.
impl AppState {
    fn layer_ids(&self) -> Vec<u64> {
        self.session
            .document
            .layers
            .iter()
            .map(|layer| layer.id)
            .collect()
    }

    fn layers_not_in(&self, before: &[u64]) -> Vec<(usize, Layer)> {
        self.session
            .document
            .layers
            .iter()
            .enumerate()
            .filter(|(_, layer)| !before.contains(&layer.id))
            .map(|(index, layer)| (index, layer.clone()))
            .collect()
    }

    fn push_inserted_layers(
        &mut self,
        description: &'static str,
        before_ids: &[u64],
        active_before: u64,
    ) {
        let inserted = self.layers_not_in(before_ids);
        if inserted.is_empty() {
            return;
        }
        let active_after = self.session.document.active_layer_id;
        self.session
            .history
            .push(Box::new(aurelia_core::history::LayersInsertedCommand {
                description,
                inserted,
                active_before,
                active_after,
            }));
    }

    /// Deletes a layer or folder (with descendants) as one undoable step.
    pub fn delete_layer_undoable(&mut self, id: u64) -> bool {
        let Some((removed, active_before)) = self.session.document.delete_layer_capturing(id)
        else {
            return false;
        };
        let active_after = self.session.document.active_layer_id;
        self.session
            .history
            .push(Box::new(aurelia_core::history::LayersRemovedCommand {
                description: "Delete Layer",
                removed,
                active_before,
                active_after,
            }));
        self.set_status("Deleted layer");
        true
    }

    /// Adds a raster layer, optionally inside a folder, as one undoable step.
    pub fn add_layer_undoable(&mut self, parent: Option<u64>) -> u64 {
        let active_before = self.session.document.active_layer_id;
        let before_ids = self.layer_ids();
        let id = self.session.document.add_layer(None);
        if let Some(parent) = parent {
            self.session.document.set_layer_parent(id, Some(parent));
        }
        self.push_inserted_layers("Add Layer", &before_ids, active_before);
        self.set_status(format!("Added Layer {id}"));
        id
    }

    /// Adds a group folder as one undoable step.
    pub fn add_group_undoable(&mut self, parent: Option<u64>) -> u64 {
        let active_before = self.session.document.active_layer_id;
        let before_ids = self.layer_ids();
        let id = self.session.document.add_group(None);
        if let Some(parent) = parent {
            self.session.document.set_layer_parent(id, Some(parent));
        }
        self.push_inserted_layers("Add Folder", &before_ids, active_before);
        self.set_status(format!("Added Folder {id}"));
        id
    }

    /// Adds an adjustment layer as one undoable step.
    pub fn add_adjustment_layer_undoable(
        &mut self,
        kind: aurelia_core::layer::AdjustmentType,
        name: Option<String>,
    ) -> u64 {
        let active_before = self.session.document.active_layer_id;
        let before_ids = self.layer_ids();
        let id = self.session.document.add_adjustment_layer(kind, name);
        self.push_inserted_layers("Add Adjustment Layer", &before_ids, active_before);
        self.set_status(format!("Added Adjustment Layer {id}"));
        id
    }

    /// Duplicates a layer (or a folder with its descendants) as one undoable step.
    pub fn duplicate_layer_undoable(&mut self, id: u64) -> Option<u64> {
        let active_before = self.session.document.active_layer_id;
        let before_ids = self.layer_ids();
        self.session.document.active_layer_id = id;
        let new_id = self.session.document.duplicate_active_layer()?;
        self.push_inserted_layers("Duplicate Layer", &before_ids, active_before);
        Some(new_id)
    }

    /// Ungroups a folder as one undoable step: undo restores the folder and re-parents its
    /// direct children to it.
    pub fn ungroup_undoable(&mut self, id: u64) -> bool {
        let Some(capture) = self.session.document.ungroup_capturing(id) else {
            return false;
        };
        self.session
            .history
            .push(Box::new(aurelia_core::history::UngroupCommand {
                group: capture.group,
                target_parent: capture.target_parent,
                children: capture.children,
                active_before: capture.active_before,
                active_after: capture.active_after,
            }));
        self.set_status("Ungrouped folder");
        true
    }

    /// Applies a discrete panel change (visibility, blend, clipping, folder membership) with an
    /// undo step.
    pub fn edit_layer_discrete(
        &mut self,
        id: u64,
        description: &'static str,
        edit: impl FnOnce(&mut Layer),
    ) {
        let Some(layer) = self.session.document.get_layer_mut(id) else {
            return;
        };
        let before = aurelia_core::history::LayerDiscreteProperties::of(layer);
        edit(layer);
        let after = aurelia_core::history::LayerDiscreteProperties::of(layer);
        if before == after {
            return;
        }
        self.session
            .history
            .push(Box::new(aurelia_core::history::LayerDiscreteCommand {
                description,
                layer_id: id,
                before,
                after,
            }));
    }

    /// Current discrete properties of a layer, for callers that mutate a widget in place.
    pub fn layer_discrete(
        &self,
        id: u64,
    ) -> Option<aurelia_core::history::LayerDiscreteProperties> {
        self.session
            .document
            .get_layer(id)
            .map(aurelia_core::history::LayerDiscreteProperties::of)
    }

    /// Records a discrete change the widget already applied, given the before-snapshot.
    pub fn record_layer_discrete(
        &mut self,
        id: u64,
        description: &'static str,
        before: aurelia_core::history::LayerDiscreteProperties,
    ) {
        let Some(after) = self.layer_discrete(id) else {
            return;
        };
        if before == after {
            return;
        }
        self.session
            .history
            .push(Box::new(aurelia_core::history::LayerDiscreteCommand {
                description,
                layer_id: id,
                before,
                after,
            }));
    }
    /// Applies a mask change (create, invert, enable/disable, remove) with an undo step.
    pub fn edit_layer_mask(
        &mut self,
        id: u64,
        description: &'static str,
        edit: impl FnOnce(&mut Document),
    ) {
        let before = self
            .session
            .document
            .get_layer(id)
            .and_then(|layer| layer.mask.clone());
        edit(&mut self.session.document);
        let after = self
            .session
            .document
            .get_layer(id)
            .and_then(|layer| layer.mask.clone());
        if before == after {
            return;
        }
        self.mask_overlay_dirty = true;
        self.session
            .history
            .push(Box::new(aurelia_core::history::LayerMaskCommand {
                description,
                layer_id: id,
                before,
                after,
            }));
    }

    /// Creates a layer mask from the current selection, undoably.
    pub fn add_layer_mask_undoable(&mut self, id: u64) {
        let selection = self.selection.clone();
        self.edit_layer_mask(id, "Add Layer Mask", |document| {
            document.add_layer_mask(id, selection.as_ref());
        });
        self.set_status("Layer mask created");
    }

    /// Inverts a layer mask, undoably.
    pub fn invert_layer_mask_undoable(&mut self, id: u64) {
        self.edit_layer_mask(id, "Invert Layer Mask", |document| {
            document.invert_layer_mask(id);
        });
        self.set_status("Layer mask inverted");
    }

    /// Enables or disables a layer mask, undoably.
    pub fn toggle_layer_mask_undoable(&mut self, id: u64) {
        let next = !self
            .session
            .document
            .get_layer(id)
            .and_then(|layer| layer.mask.as_ref())
            .map(|mask| mask.enabled)
            .unwrap_or(false);
        self.edit_layer_mask(id, "Toggle Layer Mask", |document| {
            document.set_layer_mask_enabled(id, next);
        });
        self.set_status(if next {
            "Layer mask enabled"
        } else {
            "Layer mask disabled"
        });
    }

    /// Removes a layer mask, undoably.
    pub fn remove_layer_mask_undoable(&mut self, id: u64) {
        self.edit_layer_mask(id, "Remove Layer Mask", |document| {
            document.remove_layer_mask(id);
        });
        if self.mask_editing {
            self.mask_editing = false;
        }
        self.set_status("Layer mask removed");
    }
}

#[cfg(test)]
mod layer_lifecycle_tests {
    use super::AppState;
    use aurelia_core::selection::SelectionMask;

    /// Regression for the Copy Merged panic: a selection can outlive the document it was made
    /// in (Open, canvas resize, crop), and the region must be clamped to the canvas instead of
    /// slicing past the composite buffer.
    #[test]
    fn copy_merged_clamps_a_stale_selection_to_the_canvas() {
        let mut state = AppState::new(64, 64);
        let mut selection = SelectionMask::new(100, 100);
        selection.mask.fill(255);
        selection.has_active_selection = true;
        state.selection = Some(selection);

        state.copy_merged();

        let image = state
            .clipboard
            .as_ref()
            .expect("a clamped region is copied");
        assert_eq!((image.width, image.height), (64, 64));
    }

    #[test]
    fn deleting_a_layer_is_undoable_and_dirty() {
        let mut state = AppState::new(32, 32);
        let id = state.add_layer_undoable(None);
        state.mark_saved();
        let count = state.session.document.layers.len();

        assert!(state.delete_layer_undoable(id));
        assert!(state.is_dirty(), "a delete must be unsaved work");
        assert_eq!(state.session.document.layers.len(), count - 1);

        state.session.history.undo(&mut state.session.document);
        assert_eq!(state.session.document.layers.len(), count);
        assert!(
            state.session.document.get_layer(id).is_some(),
            "undo restores the layer"
        );
    }

    #[test]
    fn deleting_a_folder_restores_its_children_on_undo() {
        let mut state = AppState::new(32, 32);
        let group = state.add_group_undoable(None);
        let child = state.add_layer_undoable(Some(group));
        assert_eq!(
            state
                .session
                .document
                .get_layer(child)
                .and_then(|l| l.parent_id),
            Some(group)
        );
        state.mark_saved();
        let count = state.session.document.layers.len();

        assert!(state.delete_layer_undoable(group));
        assert!(
            state.session.document.get_layer(child).is_none(),
            "children are removed too"
        );

        state.session.history.undo(&mut state.session.document);
        assert_eq!(state.session.document.layers.len(), count);
        assert!(state.session.document.get_layer(group).is_some());
        assert!(state.session.document.get_layer(child).is_some());
        assert_eq!(
            state
                .session
                .document
                .get_layer(child)
                .and_then(|l| l.parent_id),
            Some(group)
        );
    }

    #[test]
    fn adding_and_duplicating_layers_are_undoable() {
        let mut state = AppState::new(32, 32);
        let base = state.session.document.layers[0].id;
        let count = state.session.document.layers.len();

        state.add_layer_undoable(None);
        assert!(state.is_dirty());
        assert_eq!(state.session.document.layers.len(), count + 1);
        state.session.history.undo(&mut state.session.document);
        assert_eq!(state.session.document.layers.len(), count);

        let duplicate = state.duplicate_layer_undoable(base).expect("duplicate");
        assert_eq!(state.session.document.layers.len(), count + 1);
        state.session.history.undo(&mut state.session.document);
        assert_eq!(state.session.document.layers.len(), count);
        assert!(state.session.document.get_layer(duplicate).is_none());
    }

    #[test]
    fn mask_and_visibility_changes_are_undoable_and_dirty() {
        let mut state = AppState::new(32, 32);
        let id = state.session.document.layers[0].id;
        state.mark_saved();

        state.add_layer_mask_undoable(id);
        assert!(state
            .session
            .document
            .get_layer(id)
            .is_some_and(|l| l.mask.is_some()));
        assert!(state.is_dirty());
        state.session.history.undo(&mut state.session.document);
        assert!(state
            .session
            .document
            .get_layer(id)
            .is_some_and(|l| l.mask.is_none()));

        let visible = state
            .session
            .document
            .get_layer(id)
            .map(|l| l.visible)
            .unwrap_or(true);
        state.edit_layer_discrete(id, "Layer Visibility", |layer| layer.visible = !visible);
        assert_ne!(
            state.session.document.get_layer(id).map(|l| l.visible),
            Some(visible)
        );
        state.session.history.undo(&mut state.session.document);
        assert_eq!(
            state.session.document.get_layer(id).map(|l| l.visible),
            Some(visible)
        );
    }

    #[test]
    fn ungroup_is_undoable_and_dirty() {
        let mut state = AppState::new(32, 32);
        let group = state.add_group_undoable(None);
        let child = state.add_layer_undoable(Some(group));
        let group_index = state
            .session
            .document
            .layers
            .iter()
            .position(|layer| layer.id == group)
            .expect("group index");
        state.mark_saved();

        assert!(state.ungroup_undoable(group));
        assert!(state.is_dirty(), "an ungroup is unsaved work");
        assert!(state.session.document.get_layer(group).is_none());
        assert_eq!(
            state
                .session
                .document
                .get_layer(child)
                .and_then(|layer| layer.parent_id),
            None,
            "children are released to the folder's parent"
        );

        state.session.history.undo(&mut state.session.document);
        assert!(
            state.session.document.get_layer(group).is_some(),
            "undo restores the folder"
        );
        assert_eq!(
            state
                .session
                .document
                .layers
                .iter()
                .position(|layer| layer.id == group),
            Some(group_index),
            "the folder returns to its original index"
        );
        assert_eq!(
            state
                .session
                .document
                .get_layer(child)
                .and_then(|layer| layer.parent_id),
            Some(group),
            "children are re-parented to the restored folder"
        );

        state.session.history.redo(&mut state.session.document);
        assert!(
            state.session.document.get_layer(group).is_none(),
            "redo ungroups again"
        );
        assert_eq!(
            state
                .session
                .document
                .get_layer(child)
                .and_then(|layer| layer.parent_id),
            None
        );
    }

    #[test]
    fn ungroup_undo_restores_a_nested_folder() {
        let mut state = AppState::new(32, 32);
        let outer = state.add_group_undoable(None);
        let inner = state.add_group_undoable(Some(outer));
        let child = state.add_layer_undoable(Some(inner));
        state.mark_saved();

        assert!(state.ungroup_undoable(inner));
        assert!(state.session.document.get_layer(inner).is_none());
        assert_eq!(
            state
                .session
                .document
                .get_layer(child)
                .and_then(|layer| layer.parent_id),
            Some(outer),
            "children move up into the outer folder"
        );

        state.session.history.undo(&mut state.session.document);
        assert!(state.session.document.get_layer(inner).is_some());
        assert_eq!(
            state
                .session
                .document
                .get_layer(child)
                .and_then(|layer| layer.parent_id),
            Some(inner)
        );
        assert_eq!(
            state
                .session
                .document
                .get_layer(inner)
                .and_then(|layer| layer.parent_id),
            Some(outer)
        );
    }
}

#[cfg(test)]
mod layer_flag_tests {
    use super::AppState;

    #[test]
    fn lock_and_clip_toggles_are_undoable_and_dirty() {
        let mut state = AppState::new(16, 16);
        let id = state.session.document.layers[0].id;
        state.mark_saved();
        let before = state.layer_discrete(id).expect("layer");

        state.edit_layer_discrete(id, "Layer Flags", |layer| {
            layer.locked = true;
            layer.alpha_locked = true;
        });
        assert!(state.is_dirty(), "lock changes are unsaved work");
        let layer = state.session.document.get_layer(id).expect("layer");
        assert!(layer.locked && layer.alpha_locked);

        state.session.history.undo(&mut state.session.document);
        assert_eq!(state.layer_discrete(id), Some(before));
    }

    #[test]
    fn moving_a_layer_between_folders_is_undoable() {
        let mut state = AppState::new(16, 16);
        let base = state.session.document.layers[0].id;
        let group = state.add_group_undoable(None);
        state.mark_saved();
        let before = state.layer_discrete(base).expect("layer");
        assert_eq!(before.parent_id, None);

        state.edit_layer_discrete(base, "Move To Folder", |layer| {
            layer.parent_id = Some(group);
        });
        assert!(state.is_dirty());
        assert_eq!(
            state
                .session
                .document
                .get_layer(base)
                .and_then(|l| l.parent_id),
            Some(group)
        );

        state.session.history.undo(&mut state.session.document);
        assert_eq!(state.layer_discrete(base), Some(before));
    }
}

/// Coalesced property-edit transactions: one undo step per gesture.
impl AppState {
    /// Opens (or switches) a property-edit transaction. A session on a different layer or of a
    /// different kind is committed first, so a step can never span two layers.
    pub fn begin_layer_property_edit(&mut self, id: u64, description: &'static str) {
        if self
            .property_session
            .as_ref()
            .is_some_and(|session| session.layer_id == id && session.description == description)
        {
            return;
        }
        self.commit_layer_property_edit();
        let Some(layer) = self.session.document.get_layer(id) else {
            return;
        };
        self.property_session = Some(PropertyEditSession {
            layer_id: id,
            description,
            before: aurelia_core::history::LayerPropertiesSnapshot::of(layer),
        });
    }

    /// Commits the open transaction as one undo step. A gesture that changed nothing records
    /// nothing, so clicking into a slider without moving it does not add an empty step.
    pub fn commit_layer_property_edit(&mut self) {
        let Some(session) = self.property_session.take() else {
            return;
        };
        let Some(layer) = self.session.document.get_layer(session.layer_id) else {
            return;
        };
        let after = aurelia_core::history::LayerPropertiesSnapshot::of(layer);
        if after == session.before {
            return;
        }
        self.session
            .history
            .push(Box::new(aurelia_core::history::LayerPropertiesCommand {
                description: session.description,
                layer_id: session.layer_id,
                before: session.before,
                after,
            }));
    }

    /// True while a property transaction is open for this layer.
    pub fn property_edit_open_for(&self, id: u64) -> bool {
        self.property_session
            .as_ref()
            .is_some_and(|session| session.layer_id == id)
    }
}

#[cfg(test)]
mod property_transaction_tests {
    use super::AppState;

    #[test]
    fn an_opacity_drag_is_one_undo_step() {
        let mut state = AppState::new(16, 16);
        let id = state.session.document.layers[0].id;
        state.mark_saved();
        let generation_before = state.session.history.generation();

        state.begin_layer_property_edit(id, "Layer Opacity");
        for value in [0.9, 0.7, 0.5] {
            state.session.document.layers[0].opacity = value;
        }
        state.commit_layer_property_edit();

        assert_eq!(
            state.session.history.generation(),
            generation_before + 1,
            "one step"
        );
        assert!(state.is_dirty());
        assert_eq!(
            state
                .session
                .history
                .undo_entries()
                .last()
                .map(|entry| entry.label),
            Some("Layer Opacity")
        );

        state.session.history.undo(&mut state.session.document);
        assert_eq!(state.session.document.layers[0].opacity, 1.0);
    }

    #[test]
    fn a_rename_is_one_undo_step() {
        let mut state = AppState::new(16, 16);
        let id = state.session.document.layers[0].id;
        state.mark_saved();

        state.begin_layer_property_edit(id, "Rename Layer");
        for name in ["A", "Ar", "Art"] {
            state.session.document.layers[0].name = name.to_string();
        }
        state.commit_layer_property_edit();
        assert_eq!(state.session.document.layers[0].name, "Art");

        state.session.history.undo(&mut state.session.document);
        assert_eq!(state.session.document.layers[0].name, "Layer 1");
    }

    #[test]
    fn a_transaction_that_changed_nothing_records_no_step() {
        let mut state = AppState::new(16, 16);
        let id = state.session.document.layers[0].id;
        state.mark_saved();
        let generation_before = state.session.history.generation();

        state.begin_layer_property_edit(id, "Layer Opacity");
        state.commit_layer_property_edit();

        assert_eq!(state.session.history.generation(), generation_before);
        assert!(
            !state.is_dirty(),
            "clicking a slider without moving it is not an edit"
        );
    }

    #[test]
    fn switching_layers_commits_the_previous_transaction() {
        let mut state = AppState::new(16, 16);
        let first = state.session.document.layers[0].id;
        let second = state.add_layer_undoable(None);
        state.mark_saved();

        state.begin_layer_property_edit(first, "Layer Opacity");
        if let Some(layer) = state.session.document.get_layer_mut(first) {
            layer.opacity = 0.25;
        }
        state.begin_layer_property_edit(second, "Layer Opacity");
        assert_eq!(
            state
                .session
                .history
                .undo_entries()
                .last()
                .map(|entry| entry.label),
            Some("Layer Opacity")
        );
        state.commit_layer_property_edit();
        assert_eq!(
            state
                .session
                .document
                .get_layer(first)
                .map(|layer| layer.opacity),
            Some(0.25)
        );
    }

    #[test]
    fn adjustment_slider_session_is_one_undo_step() {
        let mut state = AppState::new(16, 16);
        let id = state.add_adjustment_layer_undoable(
            aurelia_core::layer::AdjustmentType::BrightnessContrast {
                brightness: 0.0,
                contrast: 0.0,
            },
            None,
        );
        state.mark_saved();

        state.begin_layer_property_edit(id, "Adjustment Layer");
        if let Some(adjustment) = state
            .session
            .document
            .get_layer_mut(id)
            .and_then(|layer| layer.adjustment.as_mut())
        {
            adjustment.adjustment_type = aurelia_core::layer::AdjustmentType::BrightnessContrast {
                brightness: 40.0,
                contrast: 10.0,
            };
        }
        state.commit_layer_property_edit();

        let configured = |state: &AppState| {
            state
                .session
                .document
                .get_layer(id)
                .and_then(|layer| layer.adjustment.as_ref())
                .and_then(|adjustment| match adjustment.adjustment_type {
                    aurelia_core::layer::AdjustmentType::BrightnessContrast {
                        brightness, ..
                    } => Some(brightness),
                    _ => None,
                })
        };
        assert_eq!(configured(&state), Some(40.0));
        state.session.history.undo(&mut state.session.document);
        assert_eq!(
            configured(&state),
            Some(0.0),
            "undo restores the previous values"
        );
    }
}

/// Layer-style preset library (`styles.aurp`), kept separate from the brush/gradient library.
impl AppState {
    pub fn style_preset_path() -> PathBuf {
        // A path override keeps tests and portable installs off the real profile; the normal
        // location is next to the brush library.
        if let Some(path) = std::env::var_os("AURELIA_STYLE_PRESETS_PATH") {
            return PathBuf::from(path);
        }
        Self::autosave_dir()
            .parent()
            .map(|dir| dir.join("styles.aurp"))
            .unwrap_or_else(|| std::env::temp_dir().join("aurelia-styles.aurp"))
    }

    fn style_preset_library(&self) -> aurelia_core::style_store::StylePresetLibrary {
        aurelia_core::style_store::StylePresetLibrary {
            presets: self.style_presets.clone(),
        }
    }

    /// Loads the library. A missing file is an empty library; a corrupt one is reported and
    /// leaves the in-memory list untouched rather than silently deleting user presets.
    pub fn load_style_presets(&mut self) {
        match aurelia_core::style_store::load_style_library(&Self::style_preset_path()) {
            Ok(library) => {
                self.style_presets = library.presets;
                self.style_preset_error = None;
            }
            Err(error) => {
                self.style_preset_error = Some(error.to_string());
            }
        }
    }

    pub fn save_style_presets(&mut self) -> Result<(), String> {
        match aurelia_core::style_store::save_style_library(
            &self.style_preset_library(),
            &Self::style_preset_path(),
        ) {
            Ok(()) => {
                self.style_preset_error = None;
                Ok(())
            }
            Err(error) => {
                let message = error.to_string();
                self.style_preset_error = Some(message.clone());
                Err(message)
            }
        }
    }

    /// Saves the active layer's style stack under the name in `style_preset_name`. An existing
    /// preset with the same name is replaced; otherwise the list grows within the store bound.
    pub fn save_current_style_preset(&mut self) -> bool {
        let active_id = self.session.document.active_layer_id;
        let Some(styles) = self
            .session
            .document
            .get_layer(active_id)
            .map(|layer| layer.styles.clone())
        else {
            return false;
        };
        if styles.is_empty() {
            self.style_preset_error = Some("This layer has no styles to save".into());
            return false;
        }
        let requested = self.style_preset_name.trim().to_string();
        let name = if requested.is_empty() {
            format!("Style {}", self.style_presets.len() + 1)
        } else {
            requested
        };
        if let Some(existing) = self
            .style_presets
            .iter_mut()
            .find(|preset| preset.name.eq_ignore_ascii_case(&name))
        {
            existing.styles = styles;
        } else {
            self.style_presets
                .push(aurelia_core::style_store::StylePreset::new(
                    name.clone(),
                    styles,
                ));
        }
        self.style_preset_name.clear();
        match self.save_style_presets() {
            Ok(()) => {
                self.set_status(format!("Saved style preset '{name}'"));
                true
            }
            Err(error) => {
                self.set_status(format!("Could not save style preset: {error}"));
                false
            }
        }
    }

    /// Applies a preset to the active layer as one undoable style edit.
    pub fn apply_style_preset(&mut self, index: usize) -> bool {
        let Some(preset) = self.style_presets.get(index).cloned() else {
            return false;
        };
        let active_id = self.session.document.active_layer_id;
        let stylable = self
            .session
            .document
            .get_layer(active_id)
            .is_some_and(|layer| layer.is_raster() || layer.is_text());
        if !stylable {
            self.style_preset_error = Some("Select a raster or text layer to apply a style".into());
            return false;
        }
        self.begin_layer_style_edit(active_id);
        if let Some(layer) = self.session.document.get_layer_mut(active_id) {
            layer.styles = preset.styles;
        }
        self.finish_layer_style_edit();
        self.mark_canvas_dirty();
        self.set_status(format!("Applied style preset '{}'", preset.name));
        true
    }

    pub fn delete_style_preset(&mut self, index: usize) -> bool {
        if index >= self.style_presets.len() {
            return false;
        }
        let removed = self.style_presets.remove(index);
        let _ = self.save_style_presets();
        self.set_status(format!("Deleted style preset '{}'", removed.name));
        true
    }

    pub fn import_style_presets(&mut self, path: &Path) -> Result<(), String> {
        let library = aurelia_core::style_store::load_style_library(path)
            .map_err(|error| error.to_string())?;
        self.style_presets = library.presets;
        self.save_style_presets()?;
        self.set_status(format!(
            "Imported {} style preset(s)",
            self.style_presets.len()
        ));
        Ok(())
    }

    pub fn export_style_presets(&mut self, path: &Path) -> Result<(), String> {
        aurelia_core::style_store::save_style_library(&self.style_preset_library(), path)
            .map_err(|error| error.to_string())?;
        self.set_status("Exported style presets");
        Ok(())
    }
}

#[cfg(test)]
mod style_preset_tests {
    use super::{AppState, STYLE_LIBRARY_ENV_LOCK};
    use aurelia_core::layer_style::InnerGlowStyle;

    #[test]
    fn style_presets_save_load_apply_and_undo() {
        let _guard = STYLE_LIBRARY_ENV_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let directory = super::test_dir("style-presets");
        let path = directory.join("styles.aurp");
        std::env::set_var("AURELIA_STYLE_PRESETS_PATH", &path);

        let mut state = AppState::new(32, 32);
        let id = state.session.document.layers[0].id;
        if let Some(layer) = state.session.document.get_layer_mut(id) {
            layer.styles.inner_glow = Some(InnerGlowStyle {
                radius: 3.0,
                color: aurelia_core::color::Color::WHITE,
                opacity: 0.5,
            });
        }
        state.style_preset_name = "Halo".into();
        assert!(state.save_current_style_preset());
        assert_eq!(state.style_presets.len(), 1);
        assert!(path.exists(), "the library is written to the override path");

        let mut loaded = AppState::new(16, 16);
        loaded.load_style_presets();
        assert_eq!(loaded.style_presets.len(), 1, "the library reloads");
        loaded.mark_saved();

        assert!(loaded.apply_style_preset(0));
        assert!(loaded.session.document.layers[0]
            .styles
            .inner_glow
            .is_some());
        assert!(loaded.is_dirty(), "applying a preset is an undoable edit");
        loaded.session.history.undo(&mut loaded.session.document);
        assert!(loaded.session.document.layers[0].styles.is_empty());

        assert!(loaded.delete_style_preset(0));
        assert!(loaded.style_presets.is_empty());

        std::env::remove_var("AURELIA_STYLE_PRESETS_PATH");
        let _ = std::fs::remove_dir_all(&directory);
    }
}

/// Rename and reorder operations for the style preset library. Order is the stored order.
impl AppState {
    /// Renames a preset. Empty, oversized and duplicate names are rejected with an error; the
    /// library is saved only after a valid rename.
    pub fn rename_style_preset(&mut self, index: usize, name: &str) -> bool {
        let name = name.trim();
        if index >= self.style_presets.len() {
            return false;
        }
        if name.is_empty() {
            self.style_preset_error = Some("A preset name cannot be empty".into());
            return false;
        }
        if name.len() > aurelia_core::style_store::MAX_STYLE_PRESET_NAME_BYTES {
            self.style_preset_error = Some(format!(
                "Preset names are limited to {} bytes",
                aurelia_core::style_store::MAX_STYLE_PRESET_NAME_BYTES
            ));
            return false;
        }
        if self
            .style_presets
            .iter()
            .enumerate()
            .any(|(other, preset)| other != index && preset.name.eq_ignore_ascii_case(name))
        {
            self.style_preset_error = Some(format!("A preset named '{name}' already exists"));
            return false;
        }
        let old = self.style_presets[index].name.clone();
        self.style_presets[index].name = name.to_string();
        match self.save_style_presets() {
            Ok(()) => {
                self.style_preset_error = None;
                self.style_preset_rename = name.to_string();
                self.set_status(format!("Renamed style preset '{old}' to '{name}'"));
                true
            }
            Err(error) => {
                self.style_preset_error = Some(error);
                false
            }
        }
    }

    /// Moves a preset one position earlier/later. Returns the new index so the UI can keep the
    /// selection on the moved row.
    pub fn move_style_preset(&mut self, index: usize, delta: isize) -> Option<usize> {
        if index >= self.style_presets.len() {
            return None;
        }
        let target = index as isize + delta;
        if target < 0 || target >= self.style_presets.len() as isize {
            return None;
        }
        let target = target as usize;
        self.style_presets.swap(index, target);
        if let Err(error) = self.save_style_presets() {
            self.style_preset_error = Some(error);
            return None;
        }
        self.set_status(format!("Moved style preset to position {}", target + 1));
        Some(target)
    }
}

#[cfg(test)]
mod style_preset_rename_tests {
    use super::{AppState, STYLE_LIBRARY_ENV_LOCK};
    use aurelia_core::layer_style::InnerGlowStyle;
    use aurelia_core::style_store::StylePreset;

    fn glow(radius: f32) -> aurelia_core::layer_style::LayerStyles {
        let mut styles = aurelia_core::layer_style::LayerStyles::default();
        styles.inner_glow = Some(InnerGlowStyle {
            radius,
            color: aurelia_core::color::Color::WHITE,
            opacity: 0.5,
        });
        styles
    }

    #[test]
    fn rename_and_reorder_persist_in_the_library() {
        let _guard = STYLE_LIBRARY_ENV_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let directory = super::test_dir("style-rename");
        std::env::set_var("AURELIA_STYLE_PRESETS_PATH", directory.join("styles.aurp"));

        let mut state = AppState::new(8, 8);
        state.style_presets = vec![
            StylePreset::new("One", glow(2.0)),
            StylePreset::new("Two", glow(4.0)),
        ];
        state.save_style_presets().expect("seed library");

        assert!(state.rename_style_preset(0, "First"));
        assert!(
            !state.rename_style_preset(1, "first"),
            "a case-insensitive duplicate must be rejected"
        );
        assert!(
            !state.rename_style_preset(0, "   "),
            "an empty name must be rejected"
        );
        assert_eq!(state.move_style_preset(0, 1), Some(1), "moved down");
        assert_eq!(
            state.move_style_preset(0, -1),
            None,
            "cannot move above the top"
        );
        assert_eq!(
            state.move_style_preset(1, 1),
            None,
            "cannot move past the end"
        );

        let mut loaded = AppState::new(8, 8);
        loaded.load_style_presets();
        let names: Vec<String> = loaded
            .style_presets
            .iter()
            .map(|preset| preset.name.clone())
            .collect();
        assert_eq!(names, vec!["Two".to_string(), "First".to_string()]);

        std::env::remove_var("AURELIA_STYLE_PRESETS_PATH");
        let _ = std::fs::remove_dir_all(&directory);
    }
}

/// A tab that is not active. The active document lives in `AppState::session`; switching tabs
/// swaps the two, so every existing document path keeps compiling and no per-field accessor is
/// needed.
#[derive(Debug)]
pub struct ParkedTab {
    pub id: u64,
    pub session: DocumentSession,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabInfo {
    pub id: u64,
    pub title: String,
    pub dirty: bool,
    pub active: bool,
    pub memory_bytes: usize,
}

/// Which tabs a close command applies to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseTabScope {
    All,
    Others,
}

impl DocumentSession {
    /// Approximate retained memory: layer storage plus the undo stack's retained bytes.
    pub fn estimated_bytes(&self) -> usize {
        let layers: usize = self
            .document
            .layers
            .iter()
            .map(|layer| layer.storage_len())
            .sum();
        layers + self.history.retained_bytes()
    }
}

impl AppState {
    fn session_title(session: &DocumentSession) -> String {
        session
            .document_path
            .as_ref()
            .and_then(|path| path.file_name())
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_else(|| "Untitled".to_string())
    }

    fn session_dirty(session: &DocumentSession) -> bool {
        session.history.generation() != session.saved_generation || session.editor_dirty
    }

    fn session_pristine_untitled(session: &DocumentSession) -> bool {
        session.document_path.is_none()
            && !Self::session_dirty(session)
            && session.history.generation() == 0
    }

    /// Tab strip data in display order. Cloned, so the caller can mutate the state while drawing.
    pub const MAX_TABS: usize = 16;

    /// True when `path` is already open in a tab, so opening it can focus that tab instead of
    /// loading a duplicate.
    pub fn tab_id_for_path(&self, path: &Path) -> Option<u64> {
        fn matches(left: &Path, right: &Path) -> bool {
            let left = std::fs::canonicalize(left).unwrap_or_else(|_| left.to_path_buf());
            let right = std::fs::canonicalize(right).unwrap_or_else(|_| right.to_path_buf());
            left.to_string_lossy()
                .eq_ignore_ascii_case(&right.to_string_lossy())
        }
        if self
            .session
            .document_path
            .as_ref()
            .is_some_and(|open| matches(open, path))
        {
            return Some(self.active_session_id);
        }
        self.parked_tabs
            .iter()
            .find(|tab| {
                tab.session
                    .document_path
                    .as_ref()
                    .is_some_and(|open| matches(open, path))
            })
            .map(|tab| tab.id)
    }

    /// Dirty tabs in display order, used by the quit path to prompt once per tab.
    pub fn dirty_tab_summaries(&self) -> Vec<(u64, String)> {
        self.tab_infos()
            .into_iter()
            .filter(|tab| tab.dirty)
            .map(|tab| (tab.id, tab.title))
            .collect()
    }

    pub fn tab_infos(&self) -> Vec<TabInfo> {
        self.tab_order
            .iter()
            .filter_map(|id| {
                if *id == self.active_session_id {
                    Some(TabInfo {
                        id: *id,
                        title: Self::session_title(&self.session),
                        dirty: Self::session_dirty(&self.session),
                        active: true,
                        memory_bytes: self.session.estimated_bytes(),
                    })
                } else {
                    self.parked_tabs
                        .iter()
                        .find(|tab| tab.id == *id)
                        .map(|tab| TabInfo {
                            id: tab.id,
                            title: Self::session_title(&tab.session),
                            dirty: Self::session_dirty(&tab.session),
                            active: false,
                            memory_bytes: tab.session.estimated_bytes(),
                        })
                }
            })
            .collect()
    }

    pub fn tab_dirty(&self, id: u64) -> Option<bool> {
        if id == self.active_session_id {
            Some(Self::session_dirty(&self.session))
        } else {
            self.parked_tabs
                .iter()
                .find(|tab| tab.id == id)
                .map(|tab| Self::session_dirty(&tab.session))
        }
    }

    pub fn tab_title(&self, id: u64) -> Option<String> {
        if id == self.active_session_id {
            Some(Self::session_title(&self.session))
        } else {
            self.parked_tabs
                .iter()
                .find(|tab| tab.id == id)
                .map(|tab| Self::session_title(&tab.session))
        }
    }

    pub fn active_tab_title(&self) -> String {
        Self::session_title(&self.session)
    }

    /// Commits any open gesture before the active session is swapped out.
    fn settle_active_session(&mut self) {
        self.finish_layer_style_edit();
        self.commit_layer_property_edit();
        self.finish_text_edit();
        // Keep the UI-only guide/ruler layout with the session that is being parked.
        self.sync_editor_to_document();
    }

    /// Makes `id` the active tab. Returns false when it is already active or unknown.
    pub fn switch_to_tab(&mut self, id: u64) -> bool {
        if id == self.active_session_id {
            return false;
        }
        let Some(position) = self.parked_tabs.iter().position(|tab| tab.id == id) else {
            return false;
        };
        self.settle_active_session();
        let mut incoming = self.parked_tabs.remove(position);
        std::mem::swap(&mut self.session, &mut incoming.session);
        self.parked_tabs.push(ParkedTab {
            id: self.active_session_id,
            session: incoming.session,
        });
        self.active_session_id = id;
        self.selection = None;
        self.selection_undo.clear();
        self.selection_redo.clear();
        self.selection_pending = false;
        self.selection_redo_pending = false;
        self.sync_editor_from_document();
        true
    }

    /// Opens a document as a new tab. A pristine untitled tab is reused instead of stacking a
    /// second empty document on top of it.
    pub fn open_document_in_tab(&mut self, document: Document) -> u64 {
        self.settle_active_session();
        if Self::session_pristine_untitled(&self.session) {
            self.session = DocumentSession::new(document);
            self.selection = None;
            self.sync_editor_from_document();
            return self.active_session_id;
        }
        if self.tab_order.len() >= Self::MAX_TABS {
            self.set_status(format!(
                "Tab limit reached ({}); close a tab first",
                Self::MAX_TABS
            ));
            return self.active_session_id;
        }
        let id = self.next_session_id;
        self.next_session_id += 1;
        let mut incoming = DocumentSession::new(document);
        std::mem::swap(&mut self.session, &mut incoming);
        self.parked_tabs.push(ParkedTab {
            id: self.active_session_id,
            session: incoming,
        });
        self.active_session_id = id;
        self.tab_order.push(id);
        self.selection = None;
        self.selection_undo.clear();
        self.selection_redo.clear();
        self.selection_pending = false;
        self.selection_redo_pending = false;
        self.sync_editor_from_document();
        id
    }

    /// Adds a blank document tab at the current canvas size and activates it.
    pub fn new_tab_with_current_size(&mut self) -> u64 {
        let (width, height) = (self.session.document.width, self.session.document.height);
        let id = self.open_document_in_tab(Document::new(width, height));
        self.set_status("New tab");
        id
    }

    /// Closes a tab. The active tab is replaced by its nearest neighbour; closing the last tab
    /// resets it to a blank document instead of closing the window. The caller is responsible
    /// for the unsaved-changes prompt.
    pub fn close_tab(&mut self, id: u64) -> bool {
        let Some(position) = self.tab_order.iter().position(|tab| *tab == id) else {
            return false;
        };
        if self.tab_order.len() <= 1 {
            // Keep one tab alive: a fresh untitled document, same tab id and position.
            Self::remove_session_autosave(&self.session);
            self.session = DocumentSession::new(Document::new(
                self.session.document.width,
                self.session.document.height,
            ));
            self.selection = None;
            self.selection_undo.clear();
            self.selection_redo.clear();
            self.sync_editor_from_document();
            return true;
        }
        if id == self.active_session_id {
            let neighbour = if position + 1 < self.tab_order.len() {
                self.tab_order[position + 1]
            } else {
                self.tab_order[position - 1]
            };
            if !self.switch_to_tab(neighbour) {
                return false;
            }
        }
        // The closed tab is now parked (it was active before the switch).
        if let Some(tab) = self.parked_tabs.iter().find(|tab| tab.id == id) {
            Self::remove_session_autosave(&tab.session);
        }
        self.parked_tabs.retain(|tab| tab.id != id);
        self.tab_order.retain(|tab| *tab != id);
        true
    }

    /// Moves a tab one position earlier or later in the strip.
    pub fn move_tab(&mut self, id: u64, delta: isize) -> bool {
        let Some(position) = self.tab_order.iter().position(|tab| *tab == id) else {
            return false;
        };
        let target = position as isize + delta;
        if target < 0 || target >= self.tab_order.len() as isize {
            return false;
        }
        self.tab_order.swap(position, target as usize);
        true
    }

    /// Moves `id` to an absolute position in the strip (drag-and-drop).
    pub fn move_tab_to(&mut self, id: u64, target: usize) -> bool {
        let Some(position) = self.tab_order.iter().position(|tab| *tab == id) else {
            return false;
        };
        if target >= self.tab_order.len() || position == target {
            return false;
        }
        let id = self.tab_order.remove(position);
        self.tab_order.insert(target, id);
        true
    }
}

#[cfg(test)]
mod tab_tests {
    use super::AppState;
    use aurelia_core::document::Document;

    #[derive(Debug)]
    struct Noop;

    impl aurelia_core::history::Command for Noop {
        fn name(&self) -> &'static str {
            "Noop"
        }
        fn undo(&mut self, _document: &mut Document) {}
        fn redo(&mut self, _document: &mut Document) {}
    }

    fn push_noop(state: &mut AppState) {
        state.session.history.push(Box::new(Noop));
    }

    /// Opens a document and gives it a path, the way the host does for a project file. Without a
    /// path a loaded but untouched tab still looks like the initial untitled tab.
    fn open_named(state: &mut AppState, name: &str) -> u64 {
        let id = state.open_document_in_tab(Document::new(8, 8));
        state.session.document_path = Some(std::path::PathBuf::from(name));
        id
    }

    #[test]
    fn switching_tabs_keeps_undo_and_viewport_per_session() {
        let mut state = AppState::new(16, 16);
        let first = state.active_session_id;
        state.session.zoom = 2.0;
        push_noop(&mut state);

        let second = open_named(&mut state, "second.aur");
        assert_ne!(first, second);
        assert_eq!(state.tab_order.len(), 2);
        assert_eq!(state.session.zoom, 1.0, "the new tab has its own viewport");
        push_noop(&mut state);
        let second_generation = state.session.history.generation();
        assert_eq!(second_generation, 1);

        assert!(state.switch_to_tab(first));
        assert_eq!(state.session.zoom, 2.0, "the first tab kept its viewport");
        assert_eq!(state.session.history.generation(), 1);
        push_noop(&mut state);
        assert_eq!(state.session.history.generation(), 2);

        assert!(state.switch_to_tab(second));
        assert_eq!(
            state.session.history.generation(),
            second_generation,
            "editing the first tab did not touch the second"
        );
    }

    #[test]
    fn a_pristine_untitled_tab_is_reused_when_opening_a_document() {
        let mut state = AppState::new(8, 8);
        let original = state.active_session_id;
        let reused = state.open_document_in_tab(Document::new(10, 10));
        assert_eq!(reused, original);
        assert_eq!(state.tab_order.len(), 1);

        state.mark_editor_dirty();
        let opened = state.open_document_in_tab(Document::new(12, 12));
        assert_ne!(opened, original);
        assert_eq!(
            state.tab_order.len(),
            2,
            "a dirty document gets its own tab"
        );
        assert_eq!(state.tab_infos().len(), 2);
    }

    #[test]
    fn closing_the_active_tab_activates_a_neighbour() {
        let mut state = AppState::new(8, 8);
        // Treat the initial tab as user work, so opening files stacks tabs instead of reusing it.
        state.mark_editor_dirty();
        let first = state.active_session_id;
        let second = open_named(&mut state, "second.aur");
        let third = open_named(&mut state, "third.aur");
        assert_eq!(state.tab_order, vec![first, second, third]);
        assert!(state.close_tab(third));
        assert_eq!(
            state.active_session_id, second,
            "the neighbour becomes active"
        );
        assert_eq!(state.tab_order, vec![first, second]);
        assert!(state.close_tab(second));
        assert_eq!(state.active_session_id, first);
        assert_eq!(state.tab_order, vec![first]);
    }

    #[test]
    fn closing_the_last_tab_resets_it_instead_of_leaving_nothing() {
        let mut state = AppState::new(20, 10);
        let id = state.active_session_id;
        push_noop(&mut state);
        state.mark_editor_dirty();
        assert!(state.tab_dirty(id).unwrap());
        assert!(state.close_tab(id));
        assert_eq!(state.tab_order, vec![id]);
        assert!(!state.tab_dirty(id).unwrap(), "the fresh document is clean");
        assert_eq!(state.session.history.generation(), 0);
        assert_eq!(state.session.document.width, 20, "the canvas size is kept");
    }

    #[test]
    fn closing_a_parked_tab_keeps_the_active_one() {
        let mut state = AppState::new(8, 8);
        let first = state.active_session_id;
        state.mark_editor_dirty();
        let second = open_named(&mut state, "second.aur");
        assert!(
            state.tab_dirty(first).unwrap(),
            "the parked tab stays dirty"
        );
        assert!(state.close_tab(first));
        assert_eq!(state.active_session_id, second);
        assert_eq!(state.tab_order, vec![second]);
        assert!(state.tab_infos().iter().all(|tab| tab.active));
    }

    #[test]
    fn moving_tabs_changes_only_the_display_order() {
        let mut state = AppState::new(8, 8);
        let first = state.active_session_id;
        state.mark_editor_dirty();
        let second = open_named(&mut state, "second.aur");
        state.mark_editor_dirty();
        let third = open_named(&mut state, "third.aur");
        assert!(state.move_tab(third, -1));
        assert_eq!(state.tab_order, vec![first, third, second]);
        assert_eq!(
            state.active_session_id, third,
            "moving does not change selection"
        );
        assert!(
            !state.move_tab(first, -1),
            "cannot move above the first tab"
        );
        assert!(!state.move_tab(second, 1), "cannot move past the last tab");
    }
}

#[cfg(test)]
mod autosave_multi_tab_tests {
    use super::{AppState, AUTOSAVE_ENV_LOCK};
    use aurelia_core::document::Document;

    fn snapshots() -> usize {
        std::fs::read_dir(AppState::autosave_dir())
            .map(|entries| {
                entries
                    .filter_map(|entry| entry.ok())
                    .filter(|entry| {
                        entry
                            .file_name()
                            .to_string_lossy()
                            .ends_with("-autosave.aur")
                    })
                    .count()
            })
            .unwrap_or(0)
    }

    #[test]
    fn autosave_writes_every_dirty_tab_and_closing_removes_its_snapshot() {
        let _guard = AUTOSAVE_ENV_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let directory = super::test_dir("multi-autosave");
        super::set_test_autosave_dir(Some(directory.clone()));

        let mut state = AppState::new(8, 8);
        state.autosave_interval_secs = 0;
        state.autosave_enabled = true;
        state.mark_editor_dirty();
        let first = state.active_session_id;
        let second = state.open_document_in_tab(Document::new(8, 8));
        state.session.document_path = Some(std::path::PathBuf::from("second.aur"));
        state.mark_editor_dirty();

        assert!(state.maybe_autosave(), "both dirty tabs are snapshotted");
        assert_eq!(snapshots(), 2, "one snapshot per dirty tab");

        assert!(state.close_tab(second));
        assert_eq!(snapshots(), 1, "closing a tab removes its snapshot");
        assert!(state.tab_dirty(first).unwrap());

        super::set_test_autosave_dir(None);
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn an_open_path_is_found_for_focusing() {
        let mut state = AppState::new(8, 8);
        state.session.document_path = Some(std::path::PathBuf::from("first.aur"));
        let first = state.active_session_id;
        state.mark_editor_dirty();
        let second = state.open_document_in_tab(Document::new(8, 8));
        state.session.document_path = Some(std::path::PathBuf::from("second.aur"));

        assert_eq!(
            state.tab_id_for_path(std::path::Path::new("first.aur")),
            Some(first)
        );
        assert_eq!(
            state.tab_id_for_path(std::path::Path::new("second.aur")),
            Some(second)
        );
        assert_eq!(
            state.tab_id_for_path(std::path::Path::new("missing.aur")),
            None
        );
    }
}

#[cfg(test)]
mod tab_cap_tests {
    use super::AppState;
    use aurelia_core::document::Document;

    #[test]
    fn tab_count_is_capped_at_the_documented_limit() {
        let mut state = AppState::new(4, 4);
        // Keep the initial tab, then fill the strip.
        state.mark_editor_dirty();
        for index in 1..AppState::MAX_TABS {
            state.open_document_in_tab(Document::new(4, 4));
            state.session.document_path =
                Some(std::path::PathBuf::from(format!("tab-{index}.aur")));
        }
        assert_eq!(state.tab_order.len(), AppState::MAX_TABS);
        let active = state.active_session_id;
        let refused = state.open_document_in_tab(Document::new(4, 4));
        assert_eq!(refused, active, "a new tab is not created past the cap");
        assert_eq!(state.tab_order.len(), AppState::MAX_TABS);
        assert!(
            state.status_message.contains("Tab limit"),
            "the refusal is visible: {}",
            state.status_message
        );
    }
}

/// Tab memory accounting and close-scope targets for the Phase 4 hardening.
impl AppState {
    /// Warn when all open tabs together reach this much estimated memory.
    pub const MEMORY_WARNING_BYTES: usize = 2 * 1024 * 1024 * 1024;

    pub fn session_bytes(&self, id: u64) -> Option<usize> {
        if id == self.active_session_id {
            Some(self.session.estimated_bytes())
        } else {
            self.parked_tabs
                .iter()
                .find(|tab| tab.id == id)
                .map(|tab| tab.session.estimated_bytes())
        }
    }

    pub fn total_session_bytes(&self) -> usize {
        self.session.estimated_bytes()
            + self
                .parked_tabs
                .iter()
                .map(|tab| tab.session.estimated_bytes())
                .sum::<usize>()
    }

    /// Tab ids a close command applies to, in display order.
    pub fn close_scope_targets(&self, scope: CloseTabScope) -> Vec<u64> {
        match scope {
            CloseTabScope::All => self.tab_order.clone(),
            CloseTabScope::Others => self
                .tab_order
                .iter()
                .copied()
                .filter(|id| *id != self.active_session_id)
                .collect(),
        }
    }
}

#[cfg(test)]
mod tab_hardening_tests {
    use super::{AppState, CloseTabScope};
    use aurelia_core::document::Document;

    #[test]
    fn saving_the_active_tab_leaves_the_other_tab_dirty() {
        let mut state = AppState::new(8, 8);
        state.mark_editor_dirty();
        let first = state.active_session_id;
        state.session.document_path = Some(std::path::PathBuf::from("first.aur"));
        let second = state.open_document_in_tab(Document::new(8, 8));
        state.session.document_path = Some(std::path::PathBuf::from("second.aur"));
        state.mark_editor_dirty();
        assert!(state.tab_dirty(first).unwrap());

        let path = super::test_dir("tab-save").join(format!("saved-{}.aur", second));
        state.save_project_to(&path).expect("save the active tab");
        let _ = std::fs::remove_file(&path);
        assert!(!state.tab_dirty(second).unwrap(), "saved tab is clean");
        assert!(
            state.tab_dirty(first).unwrap(),
            "the other tab's dirty marker must not move"
        );
    }

    #[test]
    fn close_scopes_cover_all_or_the_other_tabs() {
        let mut state = AppState::new(8, 8);
        state.mark_editor_dirty();
        let first = state.active_session_id;
        let second = state.open_document_in_tab(Document::new(8, 8));
        state.session.document_path = Some(std::path::PathBuf::from("second.aur"));
        let third = state.open_document_in_tab(Document::new(8, 8));
        state.session.document_path = Some(std::path::PathBuf::from("third.aur"));

        assert_eq!(
            state.close_scope_targets(CloseTabScope::All),
            vec![first, second, third]
        );
        assert_eq!(
            state.close_scope_targets(CloseTabScope::Others),
            vec![first, second],
            "the active tab is kept by Close others"
        );
    }

    #[test]
    fn memory_accounting_covers_every_tab() {
        let mut state = AppState::new(64, 64);
        state.mark_editor_dirty();
        let active = state.active_session_id;
        let parked = state.open_document_in_tab(Document::new(32, 32));
        state.session.document_path = Some(std::path::PathBuf::from("parked.aur"));
        let active_bytes = state.session_bytes(active).expect("active size");
        let parked_bytes = state.session_bytes(parked).expect("parked size");
        assert!(active_bytes > 0 && parked_bytes > 0);
        assert_eq!(
            state.total_session_bytes(),
            active_bytes + parked_bytes,
            "the total is the sum of the sessions"
        );
        assert!(state.tab_infos().iter().all(|tab| tab.memory_bytes > 0));
        assert_eq!(state.session_bytes(9999), None);
    }

    #[test]
    #[ignore = "soak: opens several 4K documents; run before a release"]
    fn multi_document_soak_with_four_k_documents() {
        let mut state = AppState::new(4, 4);
        state.mark_editor_dirty();
        let mut created = Vec::new();
        for index in 0..3 {
            let id = state.open_document_in_tab(Document::new(3840, 2160));
            if id != state.active_session_id {
                // The cap/refusal path never returns a new id, so a mismatch would surface here.
                created.push(id);
            }
            state.session.document_path =
                Some(std::path::PathBuf::from(format!("soak-{index}.aur")));
            state.session.document.add_layer(Some("Soak Layer".into()));
            state.mark_editor_dirty();
        }
        assert_eq!(state.tab_order.len(), 4);
        for id in &created {
            assert!(state.switch_to_tab(*id));
            assert!(state.session.document.width >= 3840);
        }
        assert!(state.total_session_bytes() > 0);
        for id in state.tab_order.clone() {
            assert!(state.close_tab(id));
        }
        assert_eq!(state.tab_order.len(), 1);
    }
}

#[cfg(test)]
mod recovery_multi_tab_tests {
    use super::{AppState, AUTOSAVE_ENV_LOCK};
    use aurelia_core::document::Document;

    #[test]
    fn recovery_opens_one_tab_per_snapshot() {
        let _guard = AUTOSAVE_ENV_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let directory = super::test_dir("recovery-tabs");
        super::set_test_autosave_dir(Some(directory.clone()));

        let mut source = AppState::new(8, 8);
        source.autosave_interval_secs = 0;
        source.mark_editor_dirty();
        let second = source.open_document_in_tab(Document::new(16, 16));
        source.session.document_path = Some(std::path::PathBuf::from("second.aur"));
        source.mark_editor_dirty();
        assert_eq!(second, source.active_session_id);
        assert!(source.maybe_autosave());
        let snapshots = AppState::autosave_snapshots();
        assert_eq!(snapshots.len(), 2, "one snapshot per dirty tab");

        // Startup recovery: every snapshot becomes its own tab.
        let mut restarted = AppState::new(8, 8);
        for snapshot in &snapshots {
            let document = aurelia_io::load_project_file(snapshot).expect("snapshot loads");
            restarted.open_document_in_tab(document);
            restarted.mark_dirty();
        }
        assert_eq!(restarted.tab_order.len(), 2);
        assert!(restarted.tab_infos().iter().all(|tab| tab.dirty));

        super::set_test_autosave_dir(None);
        let _ = std::fs::remove_dir_all(&directory);
    }
}

#[cfg(test)]
mod tab_drag_tests {
    use super::AppState;
    use aurelia_core::document::Document;

    #[test]
    fn move_tab_to_reorders_by_absolute_position() {
        let mut state = AppState::new(4, 4);
        state.mark_editor_dirty();
        let first = state.active_session_id;
        let mut ids = vec![first];
        for index in 0..2 {
            let id = state.open_document_in_tab(Document::new(4, 4));
            state.session.document_path =
                Some(std::path::PathBuf::from(format!("drag-{index}.aur")));
            ids.push(id);
        }
        assert_eq!(state.tab_order, ids);

        assert!(state.move_tab_to(first, 2));
        assert_eq!(state.tab_order, vec![ids[1], ids[2], first]);
        assert_eq!(
            state.active_session_id, ids[2],
            "reordering keeps the selection"
        );

        assert!(state.move_tab_to(ids[2], 0));
        assert_eq!(state.tab_order, vec![ids[2], ids[1], first]);

        assert!(
            !state.move_tab_to(ids[2], 0),
            "already at the target position"
        );
        assert!(
            !state.move_tab_to(ids[2], 9),
            "out-of-range target is rejected"
        );
        assert!(!state.move_tab_to(9999, 0), "unknown id is rejected");
    }
}

#[cfg(test)]
mod text_edit_polish_tests {
    use super::AppState;
    use glam::Vec2;

    fn type_text(state: &mut AppState, text: &str) {
        state.text.content = text.to_string();
        state.sync_active_text_layer();
    }

    fn content(state: &AppState, id: u64) -> String {
        state
            .session
            .document
            .get_layer(id)
            .and_then(|layer| layer.text.as_ref())
            .map(|config| config.content.clone())
            .unwrap_or_default()
    }

    #[test]
    fn typing_is_one_undo_step_and_marks_the_document_dirty() {
        let mut state = AppState::new(96, 64);
        state.mark_saved();
        let id = state.create_text_layer_at(Vec2::new(10.0, 10.0), None);
        assert!(state.is_dirty(), "creating a type layer is a document edit");
        state.mark_saved();
        type_text(&mut state, "Hello");
        state.commit_active_text();

        assert!(state.is_dirty(), "text edits must mark the document dirty");
        assert_eq!(content(&state, id), "Hello");
        assert_eq!(
            state.session.history.generation() - state.session.saved_generation,
            1,
            "one step for the typing gesture"
        );

        state.undo_action();
        assert_eq!(content(&state, id), "", "undo restores the empty text");
        state.redo_action();
        assert_eq!(content(&state, id), "Hello");
    }

    #[test]
    fn clearing_existing_text_keeps_the_layer_and_is_undoable() {
        let mut state = AppState::new(96, 64);
        let id = state.create_text_layer_at(Vec2::new(10.0, 10.0), None);
        type_text(&mut state, "Keep me");
        state.commit_active_text();

        state.select_text_layer(id);
        type_text(&mut state, "");
        state.commit_active_text();

        assert_eq!(
            state
                .session
                .document
                .get_layer(id)
                .and_then(|layer| layer.text.as_ref())
                .map(|c| c.content.as_str()),
            Some(""),
            "clearing existing text keeps the layer instead of destroying it"
        );
        state.undo_action();
        assert_eq!(content(&state, id), "Keep me");
    }

    #[test]
    fn moving_text_is_undoable() {
        let mut state = AppState::new(96, 64);
        let id = state.create_text_layer_at(Vec2::new(10.0, 10.0), None);
        type_text(&mut state, "Move");
        state.commit_active_text();

        state.select_text_layer(id);
        let original = state
            .session
            .document
            .get_layer(id)
            .and_then(|layer| layer.text.as_ref())
            .map(|config| config.pos_x)
            .expect("text config");
        if let Some(layer) = state.session.document.get_layer_mut(id) {
            if let Some(config) = &mut layer.text {
                config.pos_x = original + 25.0;
            }
        }
        state.finish_text_edit();

        state.undo_action();
        let restored = state
            .session
            .document
            .get_layer(id)
            .and_then(|layer| layer.text.as_ref())
            .map(|config| config.pos_x)
            .expect("text config");
        assert_eq!(restored, original, "move is one undoable text gesture");
    }
}
