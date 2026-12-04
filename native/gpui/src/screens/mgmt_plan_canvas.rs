//! Per-layer interactive PCB routing floorplanner canvas rendered in GPUI.
//! Mirrors `web/src/plan-canvas.ts` so desktop and browser show identical board geometry,
//! signal corridors with glowing multi-pass highways, diamond vias, net-count pills,
//! translucent power pours, collision-free refdes labels, and direct vertex/layer/width steering.
use crate::{art::mono_font, hub::Command, i18n::trs, screens::mgmt_plan, theme, Backplane};
use gpui::{prelude::*, *};
use lyon::tessellation::{LineCap, LineJoin};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const BOARD_TAG_BASE: u64 = 0x706c_0000;
pub const BOARD_TAG_END: u64 = 0x706c_ffff;
pub fn is_board_tag(id: u64) -> bool { (BOARD_TAG_BASE..=BOARD_TAG_END).contains(&id) }
static BOARD_TAG_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub const COMPACT_PANEL_W: u64 = 400;
pub const EXPANDED_PANEL_W: u64 = 880;
const SIDE_BY_SIDE_MIN_W: f32 = 540.0;

// PCB darkroom palette (matches reference floorplanner visual language regardless of chrome theme).
const SUBSTRATE_BG: u32 = 0x111917;
const BOARD_FILL: u32 = 0x16201d;
const EDGE_STROKE: u32 = 0xd4e0db;
const PART_FILL_SIG: u32 = 0x1f2d28;
const PART_STROKE: u32 = 0x4b6159;
const PART_STROKE_PWR: u32 = 0x9ab0a7;
const PART_OVERHANG: u32 = 0x627d72;
const REFDES_COLOR: u32 = 0xc6dad2;
const REFDES_COLOR_PWR: u32 = 0xeaf4f0;
const VIA_STROKE: u32 = 0xedf5f2;
const BADGE_BG: u32 = 0x111917;
const BADGE_FG: u32 = 0xf4faf7;
const HANDLE_BG: u32 = 0xeef5f2;
const HANDLE_ACTIVE: u32 = 0xf59e0b;
const BAD_RED: u32 = 0xef4444;

const PLACEMENT_PALETTE: &[u32] = &[
    0x38bdf8, 0x2dd4bf, 0xf59e0b, 0xc084fc, 0x84cc16, 0xf97316, 0xec4899, 0x60a5fa,
];
const QUICK_RAILS: &[&str] = &["+3V3", "+5V", "GND", "+1V8", "+12V", "VBAT"]; // i18n-ok: power rail net names

const RAIL_PALETTE: &[u32] = &[
    0xf59e0b, 0x38bdf8, 0xc084fc, 0x2dd4bf, 0xef4444, 0xa3e635, 0xf97316, 0xec4899,
];
const BUS_PALETTE: &[u32] = &[
    0x14b8a6, 0xf59e0b, 0xc084fc, 0x22c55e, 0x38bdf8, 0xef4444, 0xe879f9, 0x84cc16,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViewMode {
    Canvas,
    Split,
    List,
}
impl Default for ViewMode {
    fn default() -> Self { Self::Split }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GridMode {
    Pair,
    All,
    Single,
}
impl Default for GridMode {
    fn default() -> Self { Self::Pair }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Camera {
    pub cx: f32,
    pub cy: f32,
    pub scale: f32,
    pub fitted: f32,
    pub touched: bool,
}

impl Camera {
    pub fn fit(bbox: [f32; 4], w: f32, h: f32, pad: f32) -> Self {
        let bw = (bbox[2] - bbox[0]).abs().max(1.0);
        let bh = (bbox[3] - bbox[1]).abs().max(1.0);
        let uw = (w - pad * 2.0).max(20.0);
        let uh = (h - pad * 2.0).max(20.0);
        let scale = (uw / bw).min(uh / bh).clamp(0.05, 200.0);
        Self {
            cx: (bbox[0] + bbox[2]) * 0.5,
            cy: (bbox[1] + bbox[3]) * 0.5,
            scale,
            fitted: scale,
            touched: false,
        }
    }

    pub fn to_px(&self, x: f32, y: f32, w: f32, h: f32) -> (f32, f32) {
        (w * 0.5 + (x - self.cx) * self.scale, h * 0.5 + (y - self.cy) * self.scale)
    }

    pub fn to_world(&self, px_x: f32, px_y: f32, w: f32, h: f32) -> (f32, f32) {
        (
            self.cx + (px_x - w * 0.5) / self.scale.max(1e-4),
            self.cy + (px_y - h * 0.5) / self.scale.max(1e-4),
        )
    }

    pub fn pan(&self, dx_px: f32, dy_px: f32) -> Self {
        Self {
            cx: self.cx - dx_px / self.scale.max(1e-4),
            cy: self.cy - dy_px / self.scale.max(1e-4),
            touched: true,
            ..*self
        }
    }

    pub fn zoom(&self, factor: f32, mx: f32, my: f32, w: f32, h: f32) -> Self {
        let min_s = (self.fitted * 0.35).max(0.02);
        let max_s = (self.fitted * 24.0).max(40.0);
        let ns = (self.scale * factor).clamp(min_s, max_s);
        let (wx, wy) = self.to_world(mx, my, w, h);
        Self {
            cx: wx - (mx - w * 0.5) / ns,
            cy: wy - (my - h * 0.5) / ns,
            scale: ns,
            touched: true,
            ..*self
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DrawTool {
    Select,
    AddGroup,
    PaintZone,
}
impl Default for DrawTool {
    fn default() -> Self { Self::Select }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Hit {
    Vertex { id: String, is_plane: bool, idx: usize },
    Midpoint { id: String, is_plane: bool, seg_idx: usize, pos: [f64; 2] },
    PlacementHandle { id: String, corner: usize },
    Band { id: String },
    Region { id: String },
    Placement { id: String },
}

impl Hit {
    pub fn item_id(&self) -> &str {
        match self {
            Hit::Vertex { id, .. }
            | Hit::Midpoint { id, .. }
            | Hit::PlacementHandle { id, .. }
            | Hit::Band { id }
            | Hit::Region { id }
            | Hit::Placement { id } => id,
        }
    }
}

#[derive(Clone, Debug)]
pub enum DragAction {
    Pan { last_x: f32, last_y: f32 },
    Vertex { id: String, is_plane: bool, idx: usize },
    PlacementMove { id: String, start_wx: f64, start_wy: f64, orig_bounds: [f64; 4] },
    PlacementResize { id: String, corner: usize, orig_bounds: [f64; 4] },
    DrawBox { tool: DrawTool, start_wx: f64, start_wy: f64, cur_wx: f64, cur_wy: f64 },
}

#[derive(Clone, Debug, PartialEq)]
pub struct PlacedLabel {
    pub text: String,
    pub cx: f32,
    pub cy: f32,
}

static PARSED_PLAN_GEN: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Debug, PartialEq, Eq)]
struct PlanCacheKey {
    digest: String,
    plan_ptr: usize,
    plan_rev: u64,
    hyd_rev: Option<u64>,
    opt_rev: u64,
    opt_len: usize,
}

struct ParsedPart {
    r: String,
    b: [f32; 4],
    overhang: bool,
}

struct ParsedBand {
    id: String,
    layer: String,
    name: String,
    state: String,
    col: u32,
    width: f64,
    nets: u64,
    locked: bool,
    pts: Vec<[f64; 2]>,
    vias: Vec<[f64; 2]>,
    guides: Vec<[f64; 4]>,
    pinned_refs: Vec<String>,
    hud: (String, String),
}

struct ParsedRegion {
    id: String,
    layer: String,
    net: String,
    rail_net: String,
    clean_net: String,
    state: String,
    col: u32,
    legend_col: u32,
    locked: bool,
    outer: Vec<[f64; 2]>,
    holes: Vec<Vec<[f64; 2]>>,
    label_pt: Option<[f64; 2]>,
    hud: (String, String),
}

struct ParsedPlacement {
    id: String,
    name: String,
    col: u32,
    bounds: [f64; 4],
    locked: bool,
    show_tag_at_rest: bool,
    hud: (String, String),
}

struct ParsedPlan {
    seq: u64,
    bbox: [f32; 4],
    outline_polys: Vec<Vec<[f64; 2]>>,
    parts: Vec<ParsedPart>,
    bands: Vec<ParsedBand>,
    regions: Vec<ParsedRegion>,
    placements: Vec<ParsedPlacement>,
}

struct CachedPlanEntry {
    key: PlanCacheKey,
    _plan_arc: Arc<Value>,
    parsed: Arc<ParsedPlan>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct BaseSceneKey {
    plan_gen: u64,
    size: [u32; 2],
    cam: [u32; 3],
    has_pours: bool,
}

struct CachedBaseScene {
    key: BaseSceneKey,
    board_quad: Option<Bounds<Pixels>>,
    board_fill_path: Option<Path<Pixels>>,
    edge_path: Option<Path<Pixels>>,
    part_quads: Vec<Bounds<Pixels>>,
    part_solid_path: Option<(Path<Pixels>, Hsla)>,
    part_dash_path: Option<Path<Pixels>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct OverlaySceneKey {
    plan_gen: u64,
    size: [u32; 2],
    cam: [u32; 3],
    sel_id: Option<String>,
    hover_item: Option<String>,
}

struct CachedText {
    shaped: ShapedLine,
    origin: Point<Pixels>,
    line_height: Pixels,
}

struct CachedOverlayScene {
    key: OverlaySceneKey,
    placement_quads: Vec<(Bounds<Pixels>, Hsla)>,
    placement_paths: Vec<(Path<Pixels>, Hsla)>,
    pour_paths: Vec<(Path<Pixels>, Hsla)>,
    pour_labels: Vec<CachedText>,
    refdes_labels: Vec<CachedText>,
    tag_quads: Vec<(Bounds<Pixels>, Hsla, Hsla)>,
    tag_labels: Vec<CachedText>,
    guide_paths: Vec<(Path<Pixels>, Hsla)>,
    corridor_paths: Vec<(Path<Pixels>, Hsla)>,
    pill_quads: Vec<(Bounds<Pixels>, Hsla, Pixels, Hsla)>,
    pill_labels: Vec<CachedText>,
    hud_quad: Option<Bounds<Pixels>>,
    hud_labels: Vec<CachedText>,
}

#[derive(Default)]
struct LayerSceneCache {
    base: Option<Rc<CachedBaseScene>>,
    overlay: Option<Rc<CachedOverlayScene>>,
}

pub struct State {
    pub view_mode: ViewMode,
    pub grid_mode: GridMode,
    pub sync_zoom: bool,
    pub expanded: bool,
    pub shown_layers: Vec<String>,
    pub shared_cam: Option<Camera>,
    pub layer_cams: HashMap<String, Camera>,
    pub card_bounds: HashMap<String, Bounds<Pixels>>,
    pub hover: Option<(String, Hit)>,
    pub hover_px: Option<(f32, f32)>,
    pub selected_vertex: Option<(String, usize)>,
    pub drag: Option<(String, DragAction)>,
    pub down_pos: Option<(f32, f32)>,
    pub optimistic: HashMap<String, Value>,
    pub optimistic_at: Option<Instant>,
    pub opt_rev: u64,
    pub last_rev: Option<u64>,
    pub hydrated_req_tag: Option<u64>,
    pub hydrated_req_key: String,
    pub hydrated_req_pro: String,
    pub hydrated_rev: Option<u64>,
    pub hydrated_key: String,
    pub hydrated_board: Option<Value>,
    pub hydrated_draw: Option<Value>,
    pub hydrated_placements: Option<Value>,
    pub draw_tool: DrawTool,
    pub zone_rail_idx: usize,
    pub note_open: bool,
    pub move_layer_open: bool,
    pub note_input: Option<Entity<super::composer::Composer>>,
    pub focus: Option<FocusHandle>,
    cached_plan: Option<CachedPlanEntry>,
    scene_cache: HashMap<String, LayerSceneCache>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            view_mode: ViewMode::Split,
            grid_mode: GridMode::Pair,
            sync_zoom: true,
            expanded: false,
            shown_layers: Vec::new(),
            shared_cam: None,
            layer_cams: HashMap::new(),
            card_bounds: HashMap::new(),
            hover: None,
            hover_px: None,
            selected_vertex: None,
            drag: None,
            down_pos: None,
            optimistic: HashMap::new(),
            optimistic_at: None,
            opt_rev: 0,
            last_rev: None,
            hydrated_req_tag: None,
            hydrated_req_key: String::new(),
            hydrated_req_pro: String::new(),
            hydrated_rev: None,
            hydrated_key: String::new(),
            hydrated_board: None,
            hydrated_draw: None,
            hydrated_placements: None,
            draw_tool: DrawTool::Select,
            zone_rail_idx: 0,
            note_open: false,
            move_layer_open: false,
            note_input: None,
            focus: None,
            cached_plan: None,
            scene_cache: HashMap::new(),
        }
    }
}

impl State {
    pub fn reset(&mut self) {
        self.shown_layers.clear();
        self.shared_cam = None;
        self.layer_cams.clear();
        self.card_bounds.clear();
        self.hover = None;
        self.hover_px = None;
        self.selected_vertex = None;
        self.drag = None;
        self.down_pos = None;
        self.optimistic.clear();
        self.optimistic_at = None;
        self.opt_rev = self.opt_rev.wrapping_add(1);
        self.last_rev = None;
        self.hydrated_req_tag = None;
        self.hydrated_req_key.clear();
        self.hydrated_req_pro.clear();
        self.hydrated_rev = None;
        self.hydrated_key.clear();
        self.hydrated_board = None;
        self.hydrated_draw = None;
        self.hydrated_placements = None;
        self.draw_tool = DrawTool::Select;
        self.note_open = false;
        self.move_layer_open = false;
        self.note_input = None;
        self.cached_plan = None;
        self.scene_cache.clear();
    }

    pub fn fit_all(&mut self) {
        self.shared_cam = None;
        self.layer_cams.clear();
    }
}

pub fn parse_hex_rgb(c: &str, fallback: u32) -> u32 {
    let trimmed = c.trim().trim_start_matches('#');
    if trimmed.is_empty() {
        return fallback;
    }
    u32::from_str_radix(trimmed, 16).unwrap_or(fallback)
}

fn stable_hash(s: &str) -> usize {
    let mut h: u32 = 2166136261;
    for b in s.bytes() {
        h ^= b as u32;
        h = h.wrapping_mul(16777619);
    }
    h as usize
}

/// Distinct semantic rail colors for power planes (keeps explicit non-default hex when set).
pub fn rail_color(net: &str, fallback: &str) -> u32 {
    let lower = fallback.trim().to_ascii_lowercase();
    if !lower.is_empty() && lower != "#5a7a9a" && lower != "#8a8a8a" {
        return parse_hex_rgb(fallback, 0x5a7a9a);
    }
    let up = net.to_ascii_uppercase();
    if up.contains("3V3A") || up.contains("AVDD") || up.contains("VDDA") {
        return 0x38bdf8;
    }
    if up.contains("1V8") || up.contains("1.8V") {
        return 0xc084fc;
    }
    if up.contains("2V5") || up.contains("2.5V") {
        return 0xa3e635;
    }
    if up.contains("3V3") || up.contains("3.3V") || up.contains("VCC") {
        return 0xf59e0b;
    }
    if up.contains("5V") || up.starts_with("+5") {
        return 0xef4444;
    }
    if up.contains("12V") || up.contains("24V") {
        return 0xf97316;
    }
    if up.contains("VBAT") || up.contains("VIN") {
        return 0xec4899;
    }
    if up.contains("GND") {
        return 0x2dd4bf;
    }
    RAIL_PALETTE[stable_hash(&up) % RAIL_PALETTE.len()]
}

/// High-contrast signal corridor colors (keeps explicit non-default hex when set).
pub fn bus_color(name: &str, fallback: &str) -> u32 {
    let lower = fallback.trim().to_ascii_lowercase();
    if !lower.is_empty() && lower != "#8a8a8a" {
        return parse_hex_rgb(fallback, 0x14b8a6);
    }
    BUS_PALETTE[stable_hash(name) % BUS_PALETTE.len()]
}

/// Distinct semantic colors for component-group placement regions.
pub fn placement_color(name: &str, fallback: &str) -> u32 {
    let lower = fallback.trim().to_ascii_lowercase();
    if !lower.is_empty() && lower != "#8a8a8a" {
        return parse_hex_rgb(fallback, 0x38bdf8);
    }
    PLACEMENT_PALETTE[stable_hash(name) % PLACEMENT_PALETTE.len()]
}

pub fn active_zone_rail(ui: &State) -> &'static str {
    QUICK_RAILS[ui.zone_rail_idx % QUICK_RAILS.len()]
}

pub fn cycle_zone_rail(ui: &mut State) {
    ui.zone_rail_idx = (ui.zone_rail_idx + 1) % QUICK_RAILS.len();
}

pub fn bounds_from_val(v: &Value) -> Option<[f64; 4]> {
    let a = v.as_array()?;
    if a.len() < 4 { return None }
    let (x0, y0, x1, y1) = (a[0].as_f64()?, a[1].as_f64()?, a[2].as_f64()?, a[3].as_f64()?);
    Some([x0.min(x1), y0.min(y1), x0.max(x1), y0.max(y1)])
}

pub fn resize_bounds(orig: [f64; 4], corner: usize, wx: f64, wy: f64) -> [f64; 4] {
    let [mut x0, mut y0, mut x1, mut y1] = orig;
    match corner {
        0 => { x0 = wx; y0 = wy; }
        1 => { x1 = wx; y0 = wy; }
        2 => { x1 = wx; y1 = wy; }
        _ => { x0 = wx; y1 = wy; }
    }
    let min_span = 2.0;
    let (nx0, nx1) = if x0 <= x1 { (x0, x1.max(x0 + min_span)) } else { (x1, x0.max(x1 + min_span)) };
    let (ny0, ny1) = if y0 <= y1 { (y0, y1.max(y0 + min_span)) } else { (y1, y0.max(y1 + min_span)) };
    [
        (nx0 * 1000.0).round() / 1000.0,
        (ny0 * 1000.0).round() / 1000.0,
        (nx1 * 1000.0).round() / 1000.0,
        (ny1 * 1000.0).round() / 1000.0,
    ]
}

pub fn parts_in_bounds(board: &Value, b: [f64; 4]) -> Vec<String> {
    let mut out = Vec::new();
    for p in board["parts"].as_array().into_iter().flatten() {
        let r = p["r"].as_str().unwrap_or("");
        if r.is_empty() { continue }
        if let Some(pb) = bounds_from_val(&p["b"]) {
            let cx = (pb[0] + pb[2]) * 0.5;
            let cy = (pb[1] + pb[3]) * 0.5;
            if cx >= b[0] && cx <= b[2] && cy >= b[1] && cy <= b[3] {
                out.push(r.to_string());
            }
        }
    }
    out
}

/// Strip KiCad net markup (`+3V3_{ISO}` -> `+3V3_ISO`, `~{RST}` -> `RST`) and split hierarchical sheet path (`/Sheet/NET` -> `("NET", "Sheet")`).
pub fn format_net_name(raw: &str) -> (String, String) {
    let mut clean = String::with_capacity(raw.len());
    let chars: Vec<char> = raw.trim().chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if (chars[i] == '_' || chars[i] == '^' || chars[i] == '~') && i + 1 < chars.len() && chars[i + 1] == '{' {
            if let Some(end) = chars[i + 2..].iter().position(|&c| c == '}') {
                if chars[i] == '_' { clean.push('_'); }
                for &c in &chars[i + 2..i + 2 + end] { clean.push(c); }
                i = i + 2 + end + 1;
                continue;
            }
        }
        clean.push(chars[i]);
        i += 1;
    }
    let trimmed = clean.trim_start_matches('/');
    if let Some(slash) = trimmed.rfind('/') {
        if slash > 0 && slash + 1 < trimmed.len() {
            return (trimmed[slash + 1..].to_string(), trimmed[..slash].to_string());
        }
    }
    ((if trimmed.is_empty() { clean } else { trimmed.to_string() }), String::new())
}

/// Show a placement group tag pill at rest only for multi-part named functional groups (not single-part or bare anchor-ref names).
pub fn show_placement_tag(pl: &Value, selected: bool, hovered: bool) -> bool {
    let name = pl["name"].as_str().unwrap_or("").trim();
    if name.is_empty() { return false }
    if selected || hovered || pl["locked"] == true { return true }
    let parts = pl["parts"].as_array().map(Vec::as_slice).unwrap_or(&[]);
    if parts.len() <= 1 { return false }
    if parts.iter().any(|p| p.as_str() == Some(name)) { return false }
    true
}

pub fn pts_from_val(v: &Value) -> Vec<[f64; 2]> {
    v.as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| Some([p[0].as_f64()?, p[1].as_f64()?]))
        .collect()
}

pub fn pts_to_val(pts: &[[f64; 2]]) -> Value {
    let arr: Vec<Value> = pts
        .iter()
        .map(|[x, y]| json!([(x * 1000.0).round() / 1000.0, (y * 1000.0).round() / 1000.0]))
        .collect();
    Value::Array(arr)
}

/// Exact arc-length point along a multi-segment polyline at fraction `frac` in `0.0..=1.0`.
pub fn polyline_point_at_frac(pts: &[[f64; 2]], frac: f64) -> Option<[f64; 2]> {
    if pts.is_empty() {
        return None;
    }
    if pts.len() == 1 {
        return Some(pts[0]);
    }
    let frac = frac.clamp(0.0, 1.0);
    let mut total = 0.0f64;
    for w in pts.windows(2) {
        total += (w[1][0] - w[0][0]).hypot(w[1][1] - w[0][1]);
    }
    if total < 1e-6 {
        return Some(pts[0]);
    }
    let target = total * frac;
    let mut acc = 0.0;
    for w in pts.windows(2) {
        let len = (w[1][0] - w[0][0]).hypot(w[1][1] - w[0][1]);
        if acc + len >= target && len > 1e-9 {
            let t = (target - acc) / len;
            return Some([
                w[0][0] + (w[1][0] - w[0][0]) * t,
                w[0][1] + (w[1][1] - w[0][1]) * t,
            ]);
        }
        acc += len;
    }
    pts.last().copied()
}

/// Exact arc-length 50% midpoint of a multi-segment polyline (for net-count badge placement).
#[cfg(test)]
pub fn polyline_midpoint(pts: &[[f64; 2]]) -> Option<[f64; 2]> {
    polyline_point_at_frac(pts, 0.5)
}

/// Canonical display title for a KiCad copper layer (`L6 · SIG1`), falling back to raw `layer`.
pub fn layer_display_title(layer: &str, copper_layers: &[Value], all_layers: &[Value]) -> String {
    for src in [copper_layers, all_layers] {
        for l in src {
            if l["layer"].as_str() == Some(layer) {
                if let Some(t) = l["title"].as_str().filter(|s| !s.is_empty()) {
                    return t.to_string();
                }
            }
        }
    }
    layer.to_string()
}

/// Representative interior world-space point for labelling a power plane pour without hitting holes.
pub fn pour_label_point(outer: &[[f64; 2]], holes: &[Vec<[f64; 2]>]) -> Option<[f64; 2]> {
    if outer.len() < 3 {
        return None;
    }
    let (mut minx, mut miny, mut maxx, mut maxy) = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
    let (mut sx, mut sy) = (0.0f64, 0.0f64);
    for p in outer {
        minx = minx.min(p[0]);
        miny = miny.min(p[1]);
        maxx = maxx.max(p[0]);
        maxy = maxy.max(p[1]);
        sx += p[0];
        sy += p[1];
    }
    let n = outer.len() as f64;
    let mut cands = vec![[(minx + maxx) * 0.5, (miny + maxy) * 0.5], [sx / n, sy / n]];
    for fy in [0.5, 0.25, 0.75, 0.125, 0.875] {
        for fx in [0.5, 0.25, 0.75, 0.125, 0.875] {
            cands.push([minx + (maxx - minx) * fx, miny + (maxy - miny) * fy]);
        }
    }
    for cand in &cands {
        if point_in_ring(cand[0], cand[1], outer) && !holes.iter().any(|h| point_in_ring(cand[0], cand[1], h)) {
            return Some(*cand);
        }
    }
    None
}

pub fn insert_vertex(pts: &[[f64; 2]], seg_idx: usize, pos: [f64; 2], closed: bool) -> Vec<[f64; 2]> {
    let mut out = pts.to_vec();
    if out.is_empty() {
        return vec![pos];
    }
    let at = if closed && seg_idx + 1 >= out.len() {
        out.len()
    } else {
        (seg_idx + 1).min(out.len())
    };
    out.insert(at, pos);
    out
}

pub fn remove_vertex(pts: &[[f64; 2]], idx: usize, closed: bool) -> Option<Vec<[f64; 2]>> {
    let min_pts = if closed { 3 } else { 2 };
    if pts.len() <= min_pts || idx >= pts.len() {
        return None;
    }
    let mut out = pts.to_vec();
    out.remove(idx);
    Some(out)
}

fn dist_to_segment_sq(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let dx = bx - ax;
    let dy = by - ay;
    let len_sq = dx * dx + dy * dy;
    if len_sq < 1e-6 {
        let ex = px - ax;
        let ey = py - ay;
        return ex * ex + ey * ey;
    }
    let t = (((px - ax) * dx + (py - ay) * dy) / len_sq).clamp(0.0, 1.0);
    let cx = ax + t * dx;
    let cy = ay + t * dy;
    let ex = px - cx;
    let ey = py - cy;
    ex * ex + ey * ey
}

fn point_in_ring(x: f64, y: f64, ring: &[[f64; 2]]) -> bool {
    if ring.len() < 3 {
        return false;
    }
    let mut inside = false;
    let mut j = ring.len() - 1;
    for i in 0..ring.len() {
        let (xi, yi) = (ring[i][0], ring[i][1]);
        let (xj, yj) = (ring[j][0], ring[j][1]);
        let intersect = ((yi > y) != (yj > y)) && (x < (xj - xi) * (y - yi) / ((yj - yi) + 1e-12) + xi);
        if intersect {
            inside = !inside;
        }
        j = i;
    }
    inside
}

fn band_stroke_px(width_mm: f64, scale: f32) -> f32 {
    ((width_mm as f32) * scale).clamp(5.0, 32.0)
}

/// Priority hit-test on a layer canvas: Vertex/Midpoint/PlacementHandle > Band > Region > Placement.
pub fn hit_test(
    bands: &[Value],
    regions: &[Value],
    layer: &str,
    selected_id: Option<&str>,
    cam: &Camera,
    w: f32,
    h: f32,
    mx: f32,
    my: f32,
) -> Option<Hit> {
    hit_test_full(bands, regions, &[], layer, selected_id, cam, w, h, mx, my)
}

#[allow(clippy::too_many_arguments)]
pub fn hit_test_full(
    bands: &[Value],
    regions: &[Value],
    placements: &[Value],
    layer: &str,
    selected_id: Option<&str>,
    cam: &Camera,
    w: f32,
    h: f32,
    mx: f32,
    my: f32,
) -> Option<Hit> {
    // 1 & 2: Handles for currently selected unlocked item on this layer
    if let Some(sel) = selected_id {
        for p in placements.iter().filter(|p| p["id"] == sel) {
            if p["locked"] != true {
                if let Some(bb) = bounds_from_val(&p["bounds"]) {
                    let corners = [(bb[0], bb[1]), (bb[2], bb[1]), (bb[2], bb[3]), (bb[0], bb[3])];
                    for (ci, (cx_w, cy_w)) in corners.into_iter().enumerate() {
                        let (vx, vy) = cam.to_px(cx_w as f32, cy_w as f32, w, h);
                        if (mx - vx).hypot(my - vy) <= 10.0 {
                            return Some(Hit::PlacementHandle { id: sel.to_string(), corner: ci });
                        }
                    }
                }
            }
        }
        for b in bands.iter().filter(|b| b["layer"] == layer && b["id"] == sel) {
            if b["locked"] != true {
                let pts = pts_from_val(&b["path"]);
                for (i, p) in pts.iter().enumerate() {
                    let (vx, vy) = cam.to_px(p[0] as f32, p[1] as f32, w, h);
                    if (mx - vx).hypot(my - vy) <= 9.5 {
                        return Some(Hit::Vertex { id: sel.to_string(), is_plane: false, idx: i });
                    }
                }
                for (i, seg) in pts.windows(2).enumerate() {
                    let mid = [(seg[0][0] + seg[1][0]) * 0.5, (seg[0][1] + seg[1][1]) * 0.5];
                    let (hx, hy) = cam.to_px(mid[0] as f32, mid[1] as f32, w, h);
                    if (mx - hx).hypot(my - hy) <= 8.5 {
                        return Some(Hit::Midpoint { id: sel.to_string(), is_plane: false, seg_idx: i, pos: mid });
                    }
                }
            }
        }
        for r in regions.iter().filter(|r| r["layer"] == layer && r["id"] == sel) {
            if r["locked"] != true {
                let pts = pts_from_val(&r["outline"]);
                for (i, p) in pts.iter().enumerate() {
                    let (vx, vy) = cam.to_px(p[0] as f32, p[1] as f32, w, h);
                    if (mx - vx).hypot(my - vy) <= 9.5 {
                        return Some(Hit::Vertex { id: sel.to_string(), is_plane: true, idx: i });
                    }
                }
                let n = pts.len();
                if n >= 3 {
                    for i in 0..n {
                        let a = pts[i];
                        let b = pts[(i + 1) % n];
                        let mid = [(a[0] + b[0]) * 0.5, (a[1] + b[1]) * 0.5];
                        let (hx, hy) = cam.to_px(mid[0] as f32, mid[1] as f32, w, h);
                        if (mx - hx).hypot(my - hy) <= 8.5 {
                            return Some(Hit::Midpoint { id: sel.to_string(), is_plane: true, seg_idx: i, pos: mid });
                        }
                    }
                }
            }
        }
    }

    // 3: Bands on this layer (reverse order so top-painted wins)
    let mut best_band: Option<(f32, String)> = None;
    for b in bands.iter().filter(|b| b["layer"] == layer) {
        let pts = pts_from_val(&b["path"]);
        if pts.len() < 2 {
            continue;
        }
        let thresh = (band_stroke_px(b["width"].as_f64().unwrap_or(1.5), cam.scale) * 0.5 + 3.0).max(7.0);
        let mut min_d2 = f32::MAX;
        for wseg in pts.windows(2) {
            let (ax, ay) = cam.to_px(wseg[0][0] as f32, wseg[0][1] as f32, w, h);
            let (bx, by) = cam.to_px(wseg[1][0] as f32, wseg[1][1] as f32, w, h);
            min_d2 = min_d2.min(dist_to_segment_sq(mx, my, ax, ay, bx, by));
        }
        let d = min_d2.sqrt();
        if d <= thresh && best_band.as_ref().map_or(true, |(bd, _)| d <= *bd) {
            if let Some(id) = b["id"].as_str() {
                best_band = Some((d, id.to_string()));
            }
        }
    }
    if let Some((_, id)) = best_band {
        return Some(Hit::Band { id });
    }

    // 4: Regions on this layer (reverse order; exclude holes)
    let (wx, wy) = cam.to_world(mx, my, w, h);
    let (wx, wy) = (wx as f64, wy as f64);
    for r in regions.iter().filter(|r| r["layer"] == layer).rev() {
        let outer = pts_from_val(&r["outline"]);
        if !point_in_ring(wx, wy, &outer) {
            continue;
        }
        let in_hole = r["holes"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|h| point_in_ring(wx, wy, &pts_from_val(h)));
        if !in_hole {
            if let Some(id) = r["id"].as_str() {
                return Some(Hit::Region { id: id.to_string() });
            }
        }
    }

    // 5: Component-group placement regions (reverse order so top-painted wins)
    for p in placements.iter().rev() {
        if let Some(bb) = bounds_from_val(&p["bounds"]) {
            if wx >= bb[0] && wx <= bb[2] && wy >= bb[1] && wy <= bb[3] {
                if let Some(id) = p["id"].as_str() {
                    return Some(Hit::Placement { id: id.to_string() });
                }
            }
        }
    }
    None
}

/// Default 2-layer pair: primary signal layer (most corridors) + primary power layer (most planes).
pub fn default_layer_pair(layers: &[Value]) -> Vec<String> {
    let mut best_sig: Option<(usize, String)> = None;
    let mut best_pwr: Option<(usize, String)> = None;
    let mut all_names: Vec<String> = Vec::new();
    for l in layers {
        let name = l["layer"].as_str().unwrap_or("").to_string();
        if name.is_empty() {
            continue;
        }
        all_names.push(name.clone());
        let items = l["items"].as_array().cloned().unwrap_or_default();
        let cor_n = items.iter().filter(|i| i["kind"] == "corridor").count();
        let pln_n = items.iter().filter(|i| i["kind"] == "plane").count();
        let role = l["role"].as_str().unwrap_or("");
        if (cor_n > 0 || role == "signal") && best_sig.as_ref().map_or(true, |(c, _)| cor_n > *c) {
            best_sig = Some((cor_n, name.clone()));
        }
        if (pln_n > 0 || role == "power" || role == "plane") && best_pwr.as_ref().map_or(true, |(p, _)| pln_n > *p) {
            best_pwr = Some((pln_n, name));
        }
    }
    let mut out = Vec::new();
    if let Some((_, s)) = best_sig {
        out.push(s);
    }
    if let Some((_, p)) = best_pwr {
        if !out.contains(&p) {
            out.push(p);
        }
    }
    for n in all_names {
        if out.len() >= 2 {
            break;
        }
        if !out.contains(&n) {
            out.push(n);
        }
    }
    out
}

#[derive(Clone, Debug, PartialEq)]
pub struct PlacedPill {
    pub id: String,
    pub text: String,
    pub cx: f32,
    pub cy: f32,
    pub pw: f32,
    pub ph: f32,
    pub col: u32,
    pub sel: bool,
}

impl PlacedPill {
    pub fn rect(&self, pad: f32) -> [f32; 4] {
        [
            self.cx - self.pw * 0.5 - pad,
            self.cy - self.ph * 0.5 - pad,
            self.cx + self.pw * 0.5 + pad,
            self.cy + self.ph * 0.5 + pad,
        ]
    }
}

fn rects_overlap(a: &[f32; 4], b: &[f32; 4]) -> bool {
    !(a[2] <= b[0] || a[0] >= b[2] || a[3] <= b[1] || a[1] >= b[3])
}

/// Collision-free screen-space placement of corridor net pills (`{name} · {nets}` or `{nets}`).
pub fn place_corridor_pills(
    bands: &[&Value],
    cam: &Camera,
    w: f32,
    h: f32,
    selected_id: Option<&str>,
    hover_id: Option<&str>,
) -> Vec<PlacedPill> {
    struct BandCand<'a> {
        b: &'a Value,
        id: &'a str,
        pts: Vec<[f64; 2]>,
        nets: u64,
        sel: bool,
        hov: bool,
        px_len: f32,
        col: u32,
    }
    let mut cands = Vec::new();
    for &b in bands {
        let nets = b["nets"].as_u64().unwrap_or(0);
        if nets == 0 {
            continue;
        }
        let pts = pts_from_val(&b["path"]);
        if pts.len() < 2 {
            continue;
        }
        let id = b["id"].as_str().unwrap_or("");
        let sel = selected_id == Some(id);
        let hov = hover_id == Some(id);
        let mut px_len = 0.0f32;
        for pair in pts.windows(2) {
            let (ax, ay) = cam.to_px(pair[0][0] as f32, pair[0][1] as f32, w, h);
            let (bx, by) = cam.to_px(pair[1][0] as f32, pair[1][1] as f32, w, h);
            px_len += (bx - ax).hypot(by - ay);
        }
        let col = bus_color(b["name"].as_str().unwrap_or(id), b["color"].as_str().unwrap_or(""));
        cands.push(BandCand { b, id, pts, nets, sel, hov, px_len, col });
    }
    cands.sort_by(|a, b| {
        let pa = u8::from(a.sel || a.hov);
        let pb = u8::from(b.sel || b.hov);
        pb.cmp(&pa).then_with(|| b.nets.cmp(&a.nets)).then_with(|| a.id.cmp(b.id))
    });

    let mut placed_boxes: Vec<[f32; 4]> = Vec::new();
    let mut out = Vec::with_capacity(cands.len());
    for c in cands {
        let name = c.b["name"].as_str().unwrap_or("");
        let short_txt = c.nets.to_string();
        let full_txt = if !name.is_empty() { format!("{name} · {}", c.nets) } else { short_txt.clone() }; // i18n-ok: bus name and net count
        // Lukas Henkel style: crisp compact net-count badge by default; expand to `{name} · {nets}` on select/hover.
        let try_full = (c.sel || c.hov) && !name.is_empty();
        let texts: Vec<&str> = if try_full { vec![&full_txt, &short_txt] } else { vec![&short_txt] };
        let mut chosen: Option<PlacedPill> = None;

        'outer: for txt in &texts {
            let pw = (txt.chars().count() as f32 * 5.9 + 10.0).max(16.0);
            let ph = 15.0f32;
            for frac in [0.5, 0.35, 0.65, 0.22, 0.78] {
                let Some(pt_w) = polyline_point_at_frac(&c.pts, frac) else { continue };
                let (cx_raw, cy_raw) = cam.to_px(pt_w[0] as f32, pt_w[1] as f32, w, h);
                let cx = cx_raw.clamp(pw * 0.5 + 3.0, (w - pw * 0.5 - 3.0).max(pw * 0.5 + 3.0));
                let cy = cy_raw.clamp(ph * 0.5 + 3.0, (h - ph * 0.5 - 3.0).max(ph * 0.5 + 3.0));
                let pill = PlacedPill { id: c.id.to_string(), text: (*txt).to_string(), cx, cy, pw, ph, col: c.col, sel: c.sel };
                let r = pill.rect(2.0);
                if !placed_boxes.iter().any(|o| rects_overlap(&r, o)) {
                    chosen = Some(pill);
                    break 'outer;
                }
            }
        }
        if chosen.is_none() {
            if let Some(pt_w) = polyline_point_at_frac(&c.pts, 0.5) {
                let (cx_raw, cy_raw) = cam.to_px(pt_w[0] as f32, pt_w[1] as f32, w, h);
                let pw = (short_txt.len() as f32 * 6.5 + 8.0).max(16.0);
                let ph = 15.0f32;
                let cx = cx_raw.clamp(pw * 0.5 + 3.0, (w - pw * 0.5 - 3.0).max(pw * 0.5 + 3.0));
                for dy in [-(ph + 3.0), ph + 3.0] {
                    let cy = (cy_raw + dy).clamp(ph * 0.5 + 3.0, (h - ph * 0.5 - 3.0).max(ph * 0.5 + 3.0));
                    let pill = PlacedPill { id: c.id.to_string(), text: short_txt.clone(), cx, cy, pw, ph, col: c.col, sel: c.sel };
                    if !placed_boxes.iter().any(|o| rects_overlap(&pill.rect(2.0), o)) {
                        chosen = Some(pill);
                        break;
                    }
                }
            }
        }
        if let Some(pill) = chosen {
            placed_boxes.push(pill.rect(2.0));
            out.push(pill);
        }
    }
    out
}

/// Greedy screen-space collision-free placement of component refdes labels, avoiding pre-placed boxes.
pub fn layout_labels_avoiding(
    parts: &[Value],
    cam: &Camera,
    w: f32,
    h: f32,
    pinned: &[&str],
    blocked: &[[f32; 4]],
) -> Vec<PlacedLabel> {
    let pin_set: HashSet<&str> = pinned.iter().copied().collect();
    struct Cand<'a> {
        r: &'a str,
        cx: f32,
        cy: f32,
        box_w: f32,
        box_h: f32,
        score: f32,
    }
    let mut cands: Vec<Cand<'_>> = Vec::new();
    for p in parts {
        let r = p["r"].as_str().unwrap_or("");
        let b = match p["b"].as_array() {
            Some(a) if a.len() == 4 => [
                a[0].as_f64().unwrap_or(0.0) as f32,
                a[1].as_f64().unwrap_or(0.0) as f32,
                a[2].as_f64().unwrap_or(0.0) as f32,
                a[3].as_f64().unwrap_or(0.0) as f32,
            ],
            _ => continue,
        };
        if r.is_empty() {
            continue;
        }
        let (x0, y0) = cam.to_px(b[0], b[1], w, h);
        let (x1, y1) = cam.to_px(b[2], b[3], w, h);
        let bw = (x1 - x0).abs();
        let bh = (y1 - y0).abs();
        if bw < 13.0 || bh < 9.0 {
            continue;
        }
        let cx = (x0 + x1) * 0.5;
        let cy = (y0 + y1) * 0.5;
        if cx < 8.0 || cx > w - 8.0 || cy < 8.0 || cy > h - 8.0 {
            continue;
        }
        let is_pin = pin_set.contains(r);
        let area = bw * bh;
        let score = area + if is_pin { 10_000.0 } else { 0.0 };
        let tw = (r.len() as f32) * 5.8 + 4.0;
        let th = 11.0;
        cands.push(Cand { r, cx, cy, box_w: tw, box_h: th, score });
    }
    cands.sort_by(|a, b| b.score.total_cmp(&a.score));

    let mut placed_boxes: Vec<[f32; 4]> = blocked.to_vec();
    let mut out = Vec::new();
    for c in cands {
        let rect = [
            c.cx - c.box_w * 0.5,
            c.cy - c.box_h * 0.5,
            c.cx + c.box_w * 0.5,
            c.cy + c.box_h * 0.5,
        ];
        if !placed_boxes.iter().any(|o| rects_overlap(&rect, o)) {
            placed_boxes.push(rect);
            out.push(PlacedLabel { text: c.r.to_string(), cx: c.cx, cy: c.cy });
        }
    }
    out
}

/// Greedy screen-space collision-free placement of component refdes labels.
#[cfg(test)]
pub fn layout_labels(parts: &[Value], cam: &Camera, w: f32, h: f32, pinned: &[&str]) -> Vec<PlacedLabel> {
    layout_labels_avoiding(parts, cam, w, h, pinned, &[])
}

pub fn merge_optimistic_into_draw(draw: &Value, optimistic: &HashMap<String, Value>) -> Value {
    if optimistic.is_empty() {
        return draw.clone();
    }
    let mut out = draw.clone();
    for key in ["bands", "regions"] {
        if let Some(arr) = out[key].as_array_mut() {
            for item in arr.iter_mut() {
                if let Some(id) = item["id"].as_str() {
                    if let Some(patch) = optimistic.get(id) {
                        if let Some(obj) = patch.as_object() {
                            for (k, v) in obj {
                                item[k] = v.clone();
                            }
                            if item["state"] == "proposed" {
                                item["state"] = json!("edited");
                            }
                            item["edited"] = json!(true);
                        }
                    }
                }
            }
        }
    }
    out
}

pub fn merge_optimistic_into_layers(layers: &Value, optimistic: &HashMap<String, Value>) -> Value {
    if optimistic.is_empty() {
        return layers.clone();
    }
    let mut arr = layers.as_array().cloned().unwrap_or_default();
    let mut moved: Vec<(String, Value)> = Vec::new();
    for l in arr.iter_mut() {
        let lname = l["layer"].as_str().unwrap_or("").to_string();
        if let Some(items) = l["items"].as_array_mut() {
            items.retain_mut(|item| {
                let id = item["id"].as_str().unwrap_or("");
                if let Some(patch) = optimistic.get(id) {
                    if let Some(w) = patch.get("width") {
                        item["width"] = w.clone();
                    }
                    if let Some(lk) = patch.get("locked") {
                        item["locked"] = lk.clone();
                    }
                    if item["state"] == "proposed" {
                        item["state"] = json!("edited");
                    }
                    item["edited"] = json!(true);
                    if let Some(nl) = patch["layer"].as_str() {
                        if nl != lname {
                            moved.push((nl.to_string(), item.clone()));
                            return false;
                        }
                    }
                }
                true
            });
        }
    }
    for (target, item) in moved {
        if let Some(l) = arr.iter_mut().find(|l| l["layer"] == target) {
            if let Some(items) = l["items"].as_array_mut() {
                items.push(item);
            }
        }
    }
    Value::Array(arr)
}

pub fn merge_optimistic_into_placements(placements: &Value, optimistic: &HashMap<String, Value>) -> Vec<Value> {
    let mut arr = placements.as_array().cloned().unwrap_or_default();
    if optimistic.is_empty() {
        return arr;
    }
    arr.retain_mut(|item| {
        if let Some(id) = item["id"].as_str() {
            if let Some(patch) = optimistic.get(id) {
                if patch["__deleted"] == true {
                    return false;
                }
                if let Some(obj) = patch.as_object() {
                    for (k, v) in obj {
                        item[k] = v.clone();
                    }
                    if item["state"] == "proposed" {
                        item["state"] = json!("edited");
                    }
                }
            }
        }
        true
    });
    arr
}

pub fn resolved_placements(app: &Backplane, d: &Value) -> Vec<Value> {
    let ui = &app.screens.mgmt.plan_ui;
    let pro = &app.screens.mgmt.project;
    let rev = d["revision"].as_u64().unwrap_or(0);
    let key = format!("{pro}:{rev}");
    let use_hyd = ui.hydrated_placements.is_some()
        && ui.hydrated_key.starts_with(&format!("{pro}:"))
        && (ui.hydrated_key == key || ui.hydrated_rev.map_or(false, |hr| hr >= rev));
    let raw = if use_hyd {
        ui.hydrated_placements.as_ref().unwrap_or(&d["placements"])
    } else {
        &d["placements"]
    };
    merge_optimistic_into_placements(raw, &ui.optimistic)
}

pub fn resolved_board_and_draw(app: &Backplane, d: &Value) -> (Value, Value) {
    let ui = &app.screens.mgmt.plan_ui;
    let pro = &app.screens.mgmt.project;
    let rev = d["revision"].as_u64().unwrap_or(0);
    let key = format!("{pro}:{rev}");
    let use_hyd = ui.hydrated_board.is_some()
        && ui.hydrated_key.starts_with(&format!("{pro}:"))
        && (ui.hydrated_key == key || ui.hydrated_rev.map_or(false, |hr| hr >= rev));
    let board = if use_hyd {
        ui.hydrated_board.clone().unwrap_or_else(|| d["board"].clone())
    } else {
        d["board"].clone()
    };
    let raw_draw = if use_hyd {
        ui.hydrated_draw.clone().unwrap_or_else(|| d["draw"].clone())
    } else {
        d["draw"].clone()
    };
    (board, merge_optimistic_into_draw(&raw_draw, &ui.optimistic))
}

pub fn unwrap_board_panel(reply: &Value) -> Option<&Value> {
    if reply["ok"] == false {
        return None;
    }
    if reply["result"].is_object() && reply["result"]["panel"].is_object() {
        Some(&reply["result"]["panel"])
    } else if reply["panel"].is_object() {
        Some(&reply["panel"])
    } else {
        None
    }
}

pub fn accept_hydration_reply(req_tag: Option<u64>, reply_tag: u64, cur_pro: &str, reply: &Value) -> Option<(u64, Value, Value)> {
    if req_tag != Some(reply_tag) {
        return None;
    }
    let panel = unwrap_board_panel(reply)?;
    let r = if reply["result"].is_object() { &reply["result"] } else { reply };
    if let Some(rp) = r["pro"].as_str().filter(|s| !s.is_empty()) {
        if rp != cur_pro {
            return None;
        }
    }
    let rev = panel["revision"].as_u64().unwrap_or(0);
    Some((rev, panel["board"].clone(), panel["draw"].clone()))
}

pub fn record_hydrated_panel(ui: &mut State, pro: &str, rev: u64, board: Value, draw: Value) -> bool {
    if !ui.hydrated_req_pro.is_empty() && ui.hydrated_req_pro != pro {
        return false;
    }
    if ui.hydrated_rev.map_or(false, |prev| rev < prev) {
        return false;
    }
    ui.hydrated_rev = Some(rev);
    ui.hydrated_key = format!("{pro}:{rev}");
    ui.hydrated_board = Some(board);
    ui.hydrated_draw = Some(draw);
    ui.cached_plan = None;
    ui.scene_cache.clear();
    true
}

pub fn board_answered(app: &mut Backplane, tag: u64, reply: &Value, cx: &mut Context<Backplane>) {
    let pro = app.screens.mgmt.project.clone();
    let Some((rev, board, draw)) = accept_hydration_reply(app.screens.mgmt.plan_ui.hydrated_req_tag, tag, &pro, reply) else {
        return;
    };
    let placements = unwrap_board_panel(reply).and_then(|p| p.get("placements")).cloned();
    if record_hydrated_panel(&mut app.screens.mgmt.plan_ui, &pro, rev, board, draw) {
        if let Some(pl) = placements {
            app.screens.mgmt.plan_ui.hydrated_placements = Some(pl);
        }
        cx.notify();
    }
}

pub fn sync_revision_and_hydrate(app: &mut Backplane, d: &Value) {
    let rev = d["revision"].as_u64();
    let pro = app.screens.mgmt.project.clone();
    let ui = &mut app.screens.mgmt.plan_ui;
    if ui.last_rev != rev {
        ui.last_rev = rev;
        if !ui.optimistic.is_empty() {
            ui.optimistic.clear();
            ui.opt_rev = ui.opt_rev.wrapping_add(1);
        }
        ui.optimistic_at = None;
    } else if let Some(at) = ui.optimistic_at {
        if at.elapsed() > Duration::from_secs(3) {
            if !ui.optimistic.is_empty() {
                ui.optimistic.clear();
                ui.opt_rev = ui.opt_rev.wrapping_add(1);
            }
            ui.optimistic_at = None;
        }
    }
    let key = format!("{pro}:{}", rev.unwrap_or(0));
    if d["board_trimmed"] == true && ui.hydrated_req_key != key && !pro.is_empty() {
        let tag = BOARD_TAG_BASE + (BOARD_TAG_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed) % 0xffff);
        ui.hydrated_req_tag = Some(tag);
        ui.hydrated_req_key = key;
        ui.hydrated_req_pro = pro.clone();
        let _ = app.tx.try_send(Command::Ask("plan.get".into(), json!({"pro": pro, "board": true}), tag));
    }
}

pub fn apply_optimistic(app: &mut Backplane, id: &str, patch: Value) {
    let ui = &mut app.screens.mgmt.plan_ui;
    let entry = ui.optimistic.entry(id.to_string()).or_insert_with(|| json!({}));
    if let (Some(dst), Some(src)) = (entry.as_object_mut(), patch.as_object()) {
        for (k, v) in src {
            dst.insert(k.clone(), v.clone());
        }
    }
    ui.optimistic_at = Some(Instant::now());
    ui.opt_rev = ui.opt_rev.wrapping_add(1);
}

pub fn commit_item_fields(app: &mut Backplane, id: &str, fields: Value, cx: &mut Context<Backplane>) {
    apply_optimistic(app, id, fields.clone());
    let mut payload = json!({"ops": [{"op": "set", "id": id, "fields": fields}]});
    if let Some(b) = app.screens.mgmt.data_ref("plan")["revision"].as_u64() {
        payload["base"] = json!(b);
    }
    mgmt_plan::send(app, "plan.update", payload, cx);
}

fn patched_field<'a>(item: &'a Value, patch: Option<&'a Value>, key: &str) -> &'a Value {
    patch.and_then(|p| p.get(key)).unwrap_or_else(|| &item[key])
}

fn patched_state<'a>(item: &'a Value, patch: Option<&'a Value>) -> &'a str {
    if let Some(p) = patch {
        if let Some(st) = p.get("state").and_then(Value::as_str) {
            return st;
        }
        if item["state"] == "proposed" {
            return "edited";
        }
    }
    item["state"].as_str().unwrap_or("proposed")
}

fn parse_plan_geometry(board: &Value, draw: &Value, placements_val: &Value, optimistic: &HashMap<String, Value>) -> ParsedPlan {
    let bbox = board_bbox_f32(board);
    let outline_polys: Vec<Vec<[f64; 2]>> = board["outline"]
        .as_array()
        .into_iter()
        .flatten()
        .map(pts_from_val)
        .filter(|p| p.len() >= 3)
        .collect();
    let parts: Vec<ParsedPart> = board["parts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| {
            let arr = p["b"].as_array().filter(|a| a.len() == 4)?;
            let b = [
                arr[0].as_f64().unwrap_or(0.0) as f32,
                arr[1].as_f64().unwrap_or(0.0) as f32,
                arr[2].as_f64().unwrap_or(0.0) as f32,
                arr[3].as_f64().unwrap_or(0.0) as f32,
            ];
            Some(ParsedPart {
                r: p["r"].as_str().unwrap_or("").to_string(),
                b,
                overhang: p["o"] == true,
            })
        })
        .collect();

    let mut bands = Vec::new();
    for b in draw["bands"].as_array().into_iter().flatten() {
        let id = b["id"].as_str().unwrap_or("").to_string();
        let patch = optimistic.get(&id);
        let layer = patched_field(b, patch, "layer").as_str().unwrap_or("").to_string();
        let name = patched_field(b, patch, "name").as_str().unwrap_or("").to_string();
        let state = patched_state(b, patch).to_string();
        let raw_color = patched_field(b, patch, "color").as_str().unwrap_or("");
        let col = bus_color(if name.is_empty() { &id } else { &name }, raw_color);
        let width_opt = patched_field(b, patch, "width").as_f64();
        let width = width_opt.unwrap_or(1.5);
        let nets = patched_field(b, patch, "nets").as_u64().unwrap_or(0);
        let locked = patched_field(b, patch, "locked") == &Value::Bool(true);
        let pts = pts_from_val(patched_field(b, patch, "path"));
        let vias: Vec<[f64; 2]> = patched_field(b, patch, "vias")
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| Some([v[0].as_f64()?, v[1].as_f64()?]))
            .collect();
        let guides: Vec<[f64; 4]> = patched_field(b, patch, "guides")
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|seg| Some([seg[0].as_f64()?, seg[1].as_f64()?, seg[2].as_f64()?, seg[3].as_f64()?]))
            .collect();
        let mut pinned_refs = Vec::new();
        for k in ["from", "to"] {
            for r in b[k].as_array().into_iter().flatten().filter_map(Value::as_str) {
                pinned_refs.push(r.to_string());
            }
        }
        let (hud_name, _) = format_net_name(if name.is_empty() { &id } else { &name });
        let wd = width_opt.unwrap_or(0.0);
        let imp = b["impedance"].as_str().unwrap_or("");
        let l1 = if imp.is_empty() {
            format!("{hud_name} · {nets}n · {wd:.2}mm") // i18n-ok: compact metric hud
        } else {
            format!("{hud_name} · {nets}n · {wd:.2}mm · {imp}") // i18n-ok: compact metric hud
        };
        let names: Vec<String> = b["net_names"].as_array().into_iter().flatten().filter_map(Value::as_str).map(|s| format_net_name(s).0).collect();
        let l2 = if names.is_empty() {
            String::new()
        } else if names.len() <= 4 {
            names.join(", ")
        } else {
            format!("{}, +{}", names[..4].join(", "), names.len() - 4) // i18n-ok: net list preview
        };
        bands.push(ParsedBand { id, layer, name, state, col, width, nets, locked, pts, vias, guides, pinned_refs, hud: (l1, l2) });
    }

    let mut regions = Vec::new();
    for r in draw["regions"].as_array().into_iter().flatten() {
        let id = r["id"].as_str().unwrap_or("").to_string();
        let patch = optimistic.get(&id);
        let layer = patched_field(r, patch, "layer").as_str().unwrap_or("").to_string();
        let net = patched_field(r, patch, "net").as_str().unwrap_or("").to_string();
        let rail_net = patched_field(r, patch, "rail").as_str().filter(|s| !s.is_empty()).or_else(|| (!net.is_empty()).then_some(net.as_str())).unwrap_or(&id).to_string();
        let (clean_net, _) = format_net_name(&net);
        let state = patched_state(r, patch).to_string();
        let raw_color = patched_field(r, patch, "color").as_str().unwrap_or("");
        let col = rail_color(&net, raw_color);
        let legend_col = rail_color(&rail_net, raw_color);
        let locked = patched_field(r, patch, "locked") == &Value::Bool(true);
        let outer = pts_from_val(patched_field(r, patch, "outline"));
        let holes: Vec<Vec<[f64; 2]>> = patched_field(r, patch, "holes")
            .as_array()
            .into_iter()
            .flatten()
            .map(pts_from_val)
            .filter(|h| h.len() >= 3)
            .collect();
        let label_pt = pour_label_point(&outer, &holes);
        let (rname, rsheet) = format_net_name(&rail_net);
        let rail_lbl = if rsheet.is_empty() { rname } else { format!("{rname} ({rsheet})") }; // i18n-ok: net + sheet
        let refr = r["reference"].as_str().unwrap_or("");
        let area = r["area_mm2"].as_f64();
        let mut parts_s = vec![rail_lbl];
        if let Some(a) = area { parts_s.push(format!("{a:.1} mm²")); } // i18n-ok: metric area
        if !refr.is_empty() { parts_s.push(refr.to_string()); }
        let hud = (parts_s.join(" · "), String::new());
        regions.push(ParsedRegion { id, layer, net, rail_net, clean_net, state, col, legend_col, locked, outer, holes, label_pt, hud });
    }

    let mut placements = Vec::new();
    for pl in placements_val.as_array().into_iter().flatten() {
        let id = pl["id"].as_str().unwrap_or("").to_string();
        let patch = optimistic.get(&id);
        if patch.is_some_and(|p| p["__deleted"] == true) {
            continue;
        }
        let Some(bounds) = bounds_from_val(patched_field(pl, patch, "bounds")) else { continue };
        let name_raw = patched_field(pl, patch, "name").as_str().unwrap_or("").trim();
        let name = if name_raw.is_empty() { id.clone() } else { name_raw.to_string() };
        let col = placement_color(&name, patched_field(pl, patch, "color").as_str().unwrap_or(""));
        let locked = patched_field(pl, patch, "locked") == &Value::Bool(true);
        let ps: Vec<&str> = patched_field(pl, patch, "parts").as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        let show_tag_at_rest = !name_raw.is_empty() && ps.len() > 1 && !ps.iter().any(|&p| p == name_raw);
        let dim = format!(" · {:.1}×{:.1}mm", (bounds[2] - bounds[0]).abs(), (bounds[3] - bounds[1]).abs()); // i18n-ok: metric dims
        let l1 = format!("{name} · {}p{dim}", ps.len()); // i18n-ok: compact metric hud
        let l2 = if ps.is_empty() {
            String::new()
        } else if ps.len() <= 6 {
            ps.join(", ")
        } else {
            format!("{}, +{}", ps[..6].join(", "), ps.len() - 6) // i18n-ok: refdes list preview
        };
        placements.push(ParsedPlacement { id, name: name_raw.to_string(), col, bounds, locked, show_tag_at_rest, hud: (l1, l2) });
    }

    ParsedPlan {
        seq: PARSED_PLAN_GEN.fetch_add(1, Ordering::Relaxed),
        bbox,
        outline_polys,
        parts,
        bands,
        regions,
        placements,
    }
}

fn ensure_parsed_plan(app: &mut Backplane) -> Arc<ParsedPlan> {
    let plan_arc = app.screens.mgmt.data_arc("plan");
    let pro = app.screens.mgmt.project.as_str();
    let rev = plan_arc["revision"].as_u64().unwrap_or(0);
    let key = PlanCacheKey {
        digest: app.screens.mgmt.digest.clone(),
        plan_ptr: Arc::as_ptr(&plan_arc) as usize,
        plan_rev: rev,
        hyd_rev: app.screens.mgmt.plan_ui.hydrated_rev,
        opt_rev: app.screens.mgmt.plan_ui.opt_rev,
        opt_len: app.screens.mgmt.plan_ui.optimistic.len(),
    };
    if let Some(entry) = &app.screens.mgmt.plan_ui.cached_plan {
        if entry.key == key {
            return entry.parsed.clone();
        }
    }
    let ui = &app.screens.mgmt.plan_ui;
    let hkey = format!("{pro}:{rev}");
    let pro_prefix = format!("{pro}:");
    let use_hyd_board = ui.hydrated_board.is_some()
        && ui.hydrated_key.starts_with(&pro_prefix)
        && (ui.hydrated_key == hkey || ui.hydrated_rev.map_or(false, |hr| hr >= rev));
    let use_hyd_pl = ui.hydrated_placements.is_some()
        && ui.hydrated_key.starts_with(&pro_prefix)
        && (ui.hydrated_key == hkey || ui.hydrated_rev.map_or(false, |hr| hr >= rev));
    let board_ref = if use_hyd_board { ui.hydrated_board.as_ref().unwrap_or(&plan_arc["board"]) } else { &plan_arc["board"] };
    let draw_ref = if use_hyd_board { ui.hydrated_draw.as_ref().unwrap_or(&plan_arc["draw"]) } else { &plan_arc["draw"] };
    let pl_ref = if use_hyd_pl { ui.hydrated_placements.as_ref().unwrap_or(&plan_arc["placements"]) } else { &plan_arc["placements"] };
    let parsed = Arc::new(parse_plan_geometry(board_ref, draw_ref, pl_ref, &ui.optimistic));
    app.screens.mgmt.plan_ui.cached_plan = Some(CachedPlanEntry {
        key,
        _plan_arc: plan_arc,
        parsed: parsed.clone(),
    });
    parsed
}

#[allow(clippy::too_many_arguments)]
fn hit_test_parsed(
    plan: &ParsedPlan,
    layer: &str,
    selected_id: Option<&str>,
    cam: &Camera,
    w: f32,
    h: f32,
    mx: f32,
    my: f32,
) -> Option<Hit> {
    if let Some(sel) = selected_id {
        for p in plan.placements.iter().filter(|p| p.id == sel && !p.locked) {
            let bb = p.bounds;
            let corners = [(bb[0], bb[1]), (bb[2], bb[1]), (bb[2], bb[3]), (bb[0], bb[3])];
            for (ci, (cx_w, cy_w)) in corners.into_iter().enumerate() {
                let (vx, vy) = cam.to_px(cx_w as f32, cy_w as f32, w, h);
                if (mx - vx).hypot(my - vy) <= 10.0 {
                    return Some(Hit::PlacementHandle { id: sel.to_string(), corner: ci });
                }
            }
        }
        for b in plan.bands.iter().filter(|b| b.layer == layer && b.id == sel && !b.locked) {
            for (i, p) in b.pts.iter().enumerate() {
                let (vx, vy) = cam.to_px(p[0] as f32, p[1] as f32, w, h);
                if (mx - vx).hypot(my - vy) <= 9.5 {
                    return Some(Hit::Vertex { id: sel.to_string(), is_plane: false, idx: i });
                }
            }
            for (i, seg) in b.pts.windows(2).enumerate() {
                let mid = [(seg[0][0] + seg[1][0]) * 0.5, (seg[0][1] + seg[1][1]) * 0.5];
                let (hx, hy) = cam.to_px(mid[0] as f32, mid[1] as f32, w, h);
                if (mx - hx).hypot(my - hy) <= 8.5 {
                    return Some(Hit::Midpoint { id: sel.to_string(), is_plane: false, seg_idx: i, pos: mid });
                }
            }
        }
        for r in plan.regions.iter().filter(|r| r.layer == layer && r.id == sel && !r.locked) {
            for (i, p) in r.outer.iter().enumerate() {
                let (vx, vy) = cam.to_px(p[0] as f32, p[1] as f32, w, h);
                if (mx - vx).hypot(my - vy) <= 9.5 {
                    return Some(Hit::Vertex { id: sel.to_string(), is_plane: true, idx: i });
                }
            }
            let n = r.outer.len();
            if n >= 3 {
                for i in 0..n {
                    let a = r.outer[i];
                    let b = r.outer[(i + 1) % n];
                    let mid = [(a[0] + b[0]) * 0.5, (a[1] + b[1]) * 0.5];
                    let (hx, hy) = cam.to_px(mid[0] as f32, mid[1] as f32, w, h);
                    if (mx - hx).hypot(my - hy) <= 8.5 {
                        return Some(Hit::Midpoint { id: sel.to_string(), is_plane: true, seg_idx: i, pos: mid });
                    }
                }
            }
        }
    }

    let mut best_band: Option<(f32, &str)> = None;
    for b in plan.bands.iter().filter(|b| b.layer == layer) {
        if b.pts.len() < 2 || b.id.is_empty() { continue }
        let thresh = (band_stroke_px(b.width, cam.scale) * 0.5 + 3.0).max(7.0);
        let mut min_d2 = f32::MAX;
        for wseg in b.pts.windows(2) {
            let (ax, ay) = cam.to_px(wseg[0][0] as f32, wseg[0][1] as f32, w, h);
            let (bx, by) = cam.to_px(wseg[1][0] as f32, wseg[1][1] as f32, w, h);
            min_d2 = min_d2.min(dist_to_segment_sq(mx, my, ax, ay, bx, by));
        }
        let d = min_d2.sqrt();
        if d <= thresh && best_band.map_or(true, |(bd, _)| d <= bd) {
            best_band = Some((d, b.id.as_str()));
        }
    }
    if let Some((_, id)) = best_band {
        return Some(Hit::Band { id: id.to_string() });
    }

    let (wx, wy) = cam.to_world(mx, my, w, h);
    let (wx, wy) = (wx as f64, wy as f64);
    for r in plan.regions.iter().filter(|r| r.layer == layer).rev() {
        if r.id.is_empty() || !point_in_ring(wx, wy, &r.outer) { continue }
        if !r.holes.iter().any(|h| point_in_ring(wx, wy, h)) {
            return Some(Hit::Region { id: r.id.clone() });
        }
    }

    for p in plan.placements.iter().rev() {
        if p.id.is_empty() { continue }
        let bb = p.bounds;
        if wx >= bb[0] && wx <= bb[2] && wy >= bb[1] && wy <= bb[3] {
            return Some(Hit::Placement { id: p.id.clone() });
        }
    }
    None
}

fn board_bbox_f32(board: &Value) -> [f32; 4] {
    let bb = &board["bbox"];
    let x0 = bb[0].as_f64().unwrap_or(0.0) as f32;
    let y0 = bb[1].as_f64().unwrap_or(0.0) as f32;
    let x1 = bb[2].as_f64().unwrap_or(100.0) as f32;
    let y1 = bb[3].as_f64().unwrap_or(70.0) as f32;
    if (x1 - x0).abs() < 0.5 || (y1 - y0).abs() < 0.5 {
        [0.0, 0.0, 100.0, 70.0]
    } else {
        [x0, y0, x1, y1]
    }
}

fn alpha_col(rgb_hex: u32, alpha: u32) -> Hsla {
    rgba((rgb_hex << 8) | (alpha & 0xff)).into()
}

fn band_alphas(state: &str, selected: bool, hovered: bool) -> (u32, u32, u32, bool) {
    let (mut glow, mut body, mut core, bad) = match state {
        "approved" | "routing" => (0x2a, 0x82, 0xe8, false),
        "edited" => (0x34, 0x90, 0xf2, false),
        "routed" | "verified" => (0x16, 0x42, 0x96, false),
        "rejected" | "failed" => (0x0c, 0x20, 0x44, false),
        "blocked" => (0x2e, 0x7a, 0xe0, true),
        _ => (0x24, 0x72, 0xd8, false),
    };
    if selected {
        glow = (glow + 0x18).min(0x58);
        body = (body + 0x1e).min(0xb4);
        core = 0xff;
    } else if hovered {
        glow = (glow + 0x0e).min(0x48);
        body = (body + 0x12).min(0xa0);
    }
    (glow, body, core, bad)
}

fn region_alphas(state: &str, selected: bool, hovered: bool) -> (u32, u32, bool) {
    let (mut fill_a, mut edge_a, bad) = match state {
        "approved" | "routing" => (0xa4, 0xf2, false),
        "edited" => (0xae, 0xf8, false),
        "routed" | "verified" => (0x4c, 0xa4, false),
        "rejected" | "failed" => (0x1c, 0x4c, false),
        "blocked" => (0x8c, 0xf4, true),
        _ => (0x92, 0xe4, false),
    };
    if selected {
        fill_a = (fill_a + 0x1c).min(0xcc);
        edge_a = 0xff;
    } else if hovered {
        fill_a = (fill_a + 0x10).min(0xbc);
        edge_a = (edge_a + 0x14).min(0xff);
    }
    (fill_a, edge_a, bad)
}

fn shape_centered_text(
    window: &Window,
    text: &str,
    size_px: f32,
    color: Hsla,
    center_x: f32,
    center_y: f32,
    bold: bool,
) -> Option<CachedText> {
    if text.is_empty() {
        return None;
    }
    let mut font = mono_font();
    if bold {
        font.weight = FontWeight::BOLD;
    }
    let run = TextRun {
        len: text.len(),
        font,
        color,
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    let shaped = window
        .text_system()
        .shape_line(SharedString::from(text.to_string()), px(size_px), &[run], None);
    let x = center_x - f32::from(shaped.width) * 0.5;
    let y = center_y - size_px * 0.56;
    Some(CachedText {
        shaped,
        origin: point(px(x), px(y)),
        line_height: px(size_px * 1.25),
    })
}

fn place_corridor_pills_parsed(
    bands: &[&ParsedBand],
    cam: &Camera,
    w: f32,
    h: f32,
    selected_id: Option<&str>,
    hover_id: Option<&str>,
) -> Vec<PlacedPill> {
    struct BandCand<'a> {
        b: &'a ParsedBand,
        sel: bool,
        hov: bool,
    }
    let mut cands = Vec::new();
    for &b in bands {
        if b.nets == 0 || b.pts.len() < 2 {
            continue;
        }
        let sel = selected_id == Some(b.id.as_str());
        let hov = hover_id == Some(b.id.as_str());
        cands.push(BandCand { b, sel, hov });
    }
    cands.sort_by(|a, b| {
        let pa = u8::from(a.sel || a.hov);
        let pb = u8::from(b.sel || b.hov);
        pb.cmp(&pa).then_with(|| b.b.nets.cmp(&a.b.nets)).then_with(|| a.b.id.cmp(&b.b.id))
    });

    let mut placed_boxes: Vec<[f32; 4]> = Vec::new();
    let mut out = Vec::with_capacity(cands.len());
    for c in cands {
        let name = c.b.name.as_str();
        let short_txt = c.b.nets.to_string();
        let full_txt = if !name.is_empty() { format!("{name} · {}", c.b.nets) } else { short_txt.clone() }; // i18n-ok: bus name and net count
        let try_full = (c.sel || c.hov) && !name.is_empty();
        let texts: [&str; 2] = [full_txt.as_str(), short_txt.as_str()];
        let texts_slice = if try_full { &texts[..] } else { &texts[1..] };
        let mut chosen: Option<PlacedPill> = None;

        'outer: for &txt in texts_slice {
            let pw = (txt.chars().count() as f32 * 5.9 + 10.0).max(16.0);
            let ph = 15.0f32;
            for frac in [0.5, 0.35, 0.65, 0.22, 0.78] {
                let Some(pt_w) = polyline_point_at_frac(&c.b.pts, frac) else { continue };
                let (cx_raw, cy_raw) = cam.to_px(pt_w[0] as f32, pt_w[1] as f32, w, h);
                let cx = cx_raw.clamp(pw * 0.5 + 3.0, (w - pw * 0.5 - 3.0).max(pw * 0.5 + 3.0));
                let cy = cy_raw.clamp(ph * 0.5 + 3.0, (h - ph * 0.5 - 3.0).max(ph * 0.5 + 3.0));
                let pill = PlacedPill { id: c.b.id.clone(), text: txt.to_string(), cx, cy, pw, ph, col: c.b.col, sel: c.sel };
                let r = pill.rect(2.0);
                if !placed_boxes.iter().any(|o| rects_overlap(&r, o)) {
                    chosen = Some(pill);
                    break 'outer;
                }
            }
        }
        if chosen.is_none() {
            if let Some(pt_w) = polyline_point_at_frac(&c.b.pts, 0.5) {
                let (cx_raw, cy_raw) = cam.to_px(pt_w[0] as f32, pt_w[1] as f32, w, h);
                let pw = (short_txt.len() as f32 * 6.5 + 8.0).max(16.0);
                let ph = 15.0f32;
                let cx = cx_raw.clamp(pw * 0.5 + 3.0, (w - pw * 0.5 - 3.0).max(pw * 0.5 + 3.0));
                for dy in [-(ph + 3.0), ph + 3.0] {
                    let cy = (cy_raw + dy).clamp(ph * 0.5 + 3.0, (h - ph * 0.5 - 3.0).max(ph * 0.5 + 3.0));
                    let pill = PlacedPill { id: c.b.id.clone(), text: short_txt.clone(), cx, cy, pw, ph, col: c.b.col, sel: c.sel };
                    if !placed_boxes.iter().any(|o| rects_overlap(&pill.rect(2.0), o)) {
                        chosen = Some(pill);
                        break;
                    }
                }
            }
        }
        if let Some(pill) = chosen {
            placed_boxes.push(pill.rect(2.0));
            out.push(pill);
        }
    }
    out
}

fn layout_labels_avoiding_parsed(
    parts: &[ParsedPart],
    cam: &Camera,
    w: f32,
    h: f32,
    pinned: &[&str],
    blocked: &[[f32; 4]],
) -> Vec<PlacedLabel> {
    let pin_set: HashSet<&str> = pinned.iter().copied().collect();
    struct Cand<'a> {
        r: &'a str,
        cx: f32,
        cy: f32,
        box_w: f32,
        box_h: f32,
        score: f32,
    }
    let mut cands: Vec<Cand<'_>> = Vec::new();
    for p in parts {
        if p.r.is_empty() {
            continue;
        }
        let (x0, y0) = cam.to_px(p.b[0], p.b[1], w, h);
        let (x1, y1) = cam.to_px(p.b[2], p.b[3], w, h);
        let bw = (x1 - x0).abs();
        let bh = (y1 - y0).abs();
        if bw < 13.0 || bh < 9.0 {
            continue;
        }
        let cx = (x0 + x1) * 0.5;
        let cy = (y0 + y1) * 0.5;
        if cx < 8.0 || cx > w - 8.0 || cy < 8.0 || cy > h - 8.0 {
            continue;
        }
        let is_pin = pin_set.contains(p.r.as_str());
        let area = bw * bh;
        let score = area + if is_pin { 10_000.0 } else { 0.0 };
        let tw = (p.r.len() as f32) * 5.8 + 4.0;
        let th = 11.0;
        cands.push(Cand { r: p.r.as_str(), cx, cy, box_w: tw, box_h: th, score });
    }
    cands.sort_by(|a, b| b.score.total_cmp(&a.score));

    let mut placed_boxes: Vec<[f32; 4]> = blocked.to_vec();
    let mut out = Vec::new();
    for c in cands {
        let rect = [
            c.cx - c.box_w * 0.5,
            c.cy - c.box_h * 0.5,
            c.cx + c.box_w * 0.5,
            c.cy + c.box_h * 0.5,
        ];
        if !placed_boxes.iter().any(|o| rects_overlap(&rect, o)) {
            placed_boxes.push(rect);
            out.push(PlacedLabel { text: c.r.to_string(), cx: c.cx, cy: c.cy });
        }
    }
    out
}

fn build_base_scene(
    key: BaseSceneKey,
    plan: &ParsedPlan,
    cam: &Camera,
    w: f32,
    h: f32,
    has_pours: bool,
) -> CachedBaseScene {
    let pt = |wx: f32, wy: f32| {
        let (x, y) = cam.to_px(wx, wy, w, h);
        point(px(x), px(y))
    };

    let (board_quad, board_fill_path, edge_path) = if !plan.outline_polys.is_empty() {
        let mut pb = PathBuilder::fill().with_style(PathStyle::Fill(gpui::FillOptions::even_odd().with_tolerance(0.05)));
        for poly in &plan.outline_polys {
            for (i, p) in poly.iter().enumerate() {
                let q = pt(p[0] as f32, p[1] as f32);
                if i == 0 { pb.move_to(q); } else { pb.line_to(q); }
            }
            pb.close();
        }
        let mut epb = PathBuilder::stroke(px(1.25)).with_style(PathStyle::Stroke(
            gpui::StrokeOptions::default()
                .with_line_width(1.25)
                .with_line_cap(LineCap::Round)
                .with_line_join(LineJoin::Round)
                .with_tolerance(0.05),
        ));
        for poly in &plan.outline_polys {
            for (i, p) in poly.iter().chain(poly.first()).enumerate() {
                let q = pt(p[0] as f32, p[1] as f32);
                if i == 0 { epb.move_to(q); } else { epb.line_to(q); }
            }
        }
        (None, pb.build().ok(), epb.build().ok())
    } else {
        let bb = plan.bbox;
        let p0 = cam.to_px(bb[0], bb[1], w, h);
        let p1 = cam.to_px(bb[2], bb[3], w, h);
        let rect = Bounds::new(point(px(p0.0), px(p0.1)), size(px((p1.0 - p0.0).max(1.0)), px((p1.1 - p0.1).max(1.0))));
        let mut epb = PathBuilder::stroke(px(1.25));
        let corners = [(bb[0], bb[1]), (bb[2], bb[1]), (bb[2], bb[3]), (bb[0], bb[3]), (bb[0], bb[1])];
        for (i, (x, y)) in corners.into_iter().enumerate() {
            let q = pt(x, y);
            if i == 0 { epb.move_to(q); } else { epb.line_to(q); }
        }
        (Some(rect), None, epb.build().ok())
    };

    let mut part_quads = Vec::new();
    let mut solid_pb = PathBuilder::stroke(px(if has_pours { 0.95 } else { 0.9 }));
    let mut dash_pb = PathBuilder::stroke(px(0.95)).dash_array(&[px(4.0), px(3.0)]);
    let (mut has_solid, mut has_dash) = (false, false);
    for p in &plan.parts {
        let [x0, y0, x1, y1] = p.b;
        if !has_pours && !p.overhang {
            let (px0, py0) = cam.to_px(x0, y0, w, h);
            let (px1, py1) = cam.to_px(x1, y1, w, h);
            let bw = (px1 - px0).abs();
            let bh = (py1 - py0).abs();
            if bw >= 3.0 && bh >= 3.0 {
                part_quads.push(Bounds::new(
                    point(px(px0.min(px1)), px(py0.min(py1))),
                    size(px(bw), px(bh)),
                ));
            }
        }
        let corners = [(x0, y0), (x1, y0), (x1, y1), (x0, y1), (x0, y0)];
        let target = if p.overhang { has_dash = true; &mut dash_pb } else { has_solid = true; &mut solid_pb };
        for (i, (cx_w, cy_w)) in corners.into_iter().enumerate() {
            let q = pt(cx_w, cy_w);
            if i == 0 { target.move_to(q); } else { target.line_to(q); }
        }
    }
    let part_solid_path = if has_solid {
        let col = if has_pours { alpha_col(PART_STROKE_PWR, 0xcc) } else { alpha_col(PART_STROKE, 0xd8) };
        solid_pb.build().ok().map(|p| (p, col))
    } else {
        None
    };
    let part_dash_path = if has_dash { dash_pb.build().ok() } else { None };

    CachedBaseScene {
        key,
        board_quad,
        board_fill_path,
        edge_path,
        part_quads,
        part_solid_path,
        part_dash_path,
    }
}

#[allow(clippy::too_many_arguments)]
fn build_overlay_scene(
    window: &Window,
    key: OverlaySceneKey,
    layer: &str,
    plan: &ParsedPlan,
    cam: &Camera,
    w: f32,
    h: f32,
    selected_id: Option<&str>,
    hover_item: Option<&str>,
) -> CachedOverlayScene {
    let pt = |wx: f32, wy: f32| {
        let (x, y) = cam.to_px(wx, wy, w, h);
        point(px(x), px(y))
    };

    let regions: Vec<&ParsedRegion> = plan.regions.iter().filter(|r| r.layer == layer).collect();
    let bands: Vec<&ParsedBand> = plan.bands.iter().filter(|b| b.layer == layer).collect();
    let has_pours = !regions.is_empty();

    let mut placement_quads = Vec::new();
    let mut placement_paths = Vec::new();
    for pl in &plan.placements {
        let sel = selected_id == Some(pl.id.as_str());
        let hov = hover_item == Some(pl.id.as_str());
        if has_pours && !sel && !hov {
            continue;
        }
        let bb = pl.bounds;
        let (x0, y0) = cam.to_px(bb[0] as f32, bb[1] as f32, w, h);
        let (x1, y1) = cam.to_px(bb[2] as f32, bb[3] as f32, w, h);
        let rx = x0.min(x1);
        let ry = y0.min(y1);
        let rw = (x1 - x0).abs().max(2.0);
        let rh = (y1 - y0).abs().max(2.0);
        let fill_a = if sel { 0x28 } else if hov { 0x1e } else { 0x07 };
        placement_quads.push((Bounds::new(point(px(rx), px(ry)), size(px(rw), px(rh))), alpha_col(pl.col, fill_a)));
        let sw = if sel { 1.8 } else if hov { 1.25 } else { 0.9 };
        let mut pb = PathBuilder::stroke(px(sw)).dash_array(&[px(5.0), px(3.0)]);
        for (i, (px_x, px_y)) in [(rx, ry), (rx + rw, ry), (rx + rw, ry + rh), (rx, ry + rh), (rx, ry)].into_iter().enumerate() {
            let q = point(px(px_x), px(px_y));
            if i == 0 { pb.move_to(q); } else { pb.line_to(q); }
        }
        if let Ok(path) = pb.build() {
            let scol = if sel { alpha_col(0xffffff, 0xe8) } else { alpha_col(pl.col, if hov { 0xd0 } else { 0x48 }) };
            placement_paths.push((path, scol));
        }
    }

    let mut pour_paths = Vec::new();
    let mut pour_labels = Vec::new();
    for r in &regions {
        if r.outer.len() < 3 {
            continue;
        }
        let sel = selected_id == Some(r.id.as_str());
        let hov = hover_item == Some(r.id.as_str());
        let (fa, oa, bad) = region_alphas(&r.state, sel, hov);

        let mut fpb = PathBuilder::fill().with_style(PathStyle::Fill(gpui::FillOptions::even_odd().with_tolerance(0.05)));
        for (i, p) in r.outer.iter().enumerate() {
            let q = pt(p[0] as f32, p[1] as f32);
            if i == 0 { fpb.move_to(q); } else { fpb.line_to(q); }
        }
        fpb.close();
        for hole in &r.holes {
            for (i, p) in hole.iter().enumerate() {
                let q = pt(p[0] as f32, p[1] as f32);
                if i == 0 { fpb.move_to(q); } else { fpb.line_to(q); }
            }
            fpb.close();
        }
        if let Ok(path) = fpb.build() {
            pour_paths.push((path, alpha_col(r.col, fa)));
        }

        let sw = if sel || bad { 2.0 } else { 1.25 };
        let mut spb = PathBuilder::stroke(px(sw)).with_style(PathStyle::Stroke(
            gpui::StrokeOptions::default()
                .with_line_width(sw)
                .with_line_join(LineJoin::Round)
                .with_tolerance(0.05),
        ));
        for (i, p) in r.outer.iter().chain(r.outer.first()).enumerate() {
            let q = pt(p[0] as f32, p[1] as f32);
            if i == 0 { spb.move_to(q); } else { spb.line_to(q); }
        }
        if let Ok(path) = spb.build() {
            let scol = if bad { alpha_col(BAD_RED, 0xf2) } else if sel { alpha_col(0xffffff, 0xe8) } else { alpha_col(r.col, oa) };
            pour_paths.push((path, scol));
        }

        if !r.net.is_empty() && (sel || hov) {
            if let Some(lp) = r.label_pt {
                let (lx, ly) = cam.to_px(lp[0] as f32, lp[1] as f32, w, h);
                if let Some(t) = shape_centered_text(window, &r.clean_net, 10.0, alpha_col(BADGE_FG, 0xeb), lx, ly, true) {
                    pour_labels.push(t);
                }
            }
        }
    }

    let pills = place_corridor_pills_parsed(&bands, cam, w, h, selected_id, hover_item);
    let pill_boxes: Vec<[f32; 4]> = pills.iter().map(|p| p.rect(1.0)).collect();
    let mut pinned_refs: Vec<&str> = Vec::new();
    for b in &bands {
        for r in &b.pinned_refs {
            pinned_refs.push(r.as_str());
        }
    }
    let ref_col = if has_pours { alpha_col(REFDES_COLOR_PWR, 0xe8) } else { alpha_col(REFDES_COLOR, 0xd8) };
    let mut refdes_labels = Vec::new();
    for lbl in layout_labels_avoiding_parsed(&plan.parts, cam, w, h, &pinned_refs, &pill_boxes) {
        if let Some(t) = shape_centered_text(window, &lbl.text, 9.5, ref_col, lbl.cx, lbl.cy, has_pours) {
            refdes_labels.push(t);
        }
    }

    let mut placed_tag_boxes: Vec<[f32; 4]> = pill_boxes;
    let mut sorted_pls: Vec<&ParsedPlacement> = plan.placements.iter().collect();
    sorted_pls.sort_by(|a, b| {
        let pa = u8::from(selected_id == Some(a.id.as_str()) || hover_item == Some(a.id.as_str()));
        let pb = u8::from(selected_id == Some(b.id.as_str()) || hover_item == Some(b.id.as_str()));
        pb.cmp(&pa)
    });
    let mut tag_quads = Vec::new();
    let mut tag_labels = Vec::new();
    for pl in sorted_pls {
        if pl.name.is_empty() { continue }
        let sel = selected_id == Some(pl.id.as_str());
        let hov = hover_item == Some(pl.id.as_str());
        if has_pours && !sel && !hov { continue }
        if !(sel || hov || pl.locked || pl.show_tag_at_rest) { continue }
        let bb = pl.bounds;
        let (x0, y0) = cam.to_px(bb[0] as f32, bb[1] as f32, w, h);
        let (x1, y1) = cam.to_px(bb[2] as f32, bb[3] as f32, w, h);
        let rx = x0.min(x1);
        let ry = y0.min(y1);
        let rw = (x1 - x0).abs();
        let rh = (y1 - y0).abs();
        if rw < 38.0 || rh < 20.0 { continue }
        let tag = if pl.locked { format!("{} 🔒", pl.name) } else { pl.name.clone() }; // i18n-ok: group label
        let tw = (tag.chars().count() as f32 * 6.2 + 12.0).min(rw - 4.0).max(24.0);
        let th = 14.0f32;
        let bx0 = rx + 2.0;
        let by0 = ry + 2.0;
        let tbox = [bx0 - 1.0, by0 - 1.0, bx0 + tw + 1.0, by0 + th + 1.0];
        if !sel && !hov && placed_tag_boxes.iter().any(|o| rects_overlap(&tbox, o)) {
            continue;
        }
        placed_tag_boxes.push(tbox);
        tag_quads.push((
            Bounds::new(point(px(bx0), px(by0)), size(px(tw), px(th))),
            alpha_col(SUBSTRATE_BG, 0xdc),
            alpha_col(if sel { 0xffffff } else { pl.col }, 0xb8),
        ));
        if let Some(t) = shape_centered_text(window, &tag, 9.0, alpha_col(if sel { 0xffffff } else { pl.col }, 0xf8), bx0 + tw * 0.5, by0 + th * 0.5, true) {
            tag_labels.push(t);
        }
    }

    let mut guide_paths = Vec::new();
    for b in &bands {
        if b.guides.is_empty() { continue }
        let active = selected_id == Some(b.id.as_str()) || hover_item == Some(b.id.as_str());
        let mut gpb = PathBuilder::stroke(px(if active { 1.15 } else { 0.85 }));
        for seg in &b.guides {
            gpb.move_to(pt(seg[0] as f32, seg[1] as f32));
            gpb.line_to(pt(seg[2] as f32, seg[3] as f32));
        }
        if let Ok(path) = gpb.build() {
            guide_paths.push((path, alpha_col(b.col, if active { 0x8c } else { 0x4d })));
        }
    }

    let mut corridor_paths = Vec::new();
    for b in &bands {
        if b.pts.len() < 2 { continue }
        let sel = selected_id == Some(b.id.as_str());
        let hov = hover_item == Some(b.id.as_str());
        let (glow_a, body_a, core_a, bad) = band_alphas(&b.state, sel, hov);
        let wpx = band_stroke_px(b.width, cam.scale);

        let stroke_poly = |sw: f32| {
            let mut pb = PathBuilder::stroke(px(sw)).with_style(PathStyle::Stroke(
                gpui::StrokeOptions::default()
                    .with_line_width(sw)
                    .with_line_cap(LineCap::Round)
                    .with_line_join(LineJoin::Round)
                    .with_tolerance(0.05),
            ));
            for (i, p) in b.pts.iter().enumerate() {
                let q = pt(p[0] as f32, p[1] as f32);
                if i == 0 { pb.move_to(q); } else { pb.line_to(q); }
            }
            pb.build().ok()
        };

        if let Some(p) = stroke_poly(wpx + 6.0) {
            corridor_paths.push((p, alpha_col(b.col, glow_a)));
        }
        if bad || sel {
            if let Some(p) = stroke_poly(wpx + 2.5) {
                corridor_paths.push((p, alpha_col(if bad { BAD_RED } else { 0xffffff }, if bad { 0xe8 } else { 0xb8 })));
            }
        }
        if let Some(p) = stroke_poly(wpx) {
            corridor_paths.push((p, alpha_col(b.col, body_a)));
        }
        if let Some(p) = stroke_poly((wpx * 0.34).clamp(1.8, 5.0)) {
            corridor_paths.push((p, alpha_col(b.col, core_a)));
        }

        if !b.vias.is_empty() {
            let mut fpb = PathBuilder::fill();
            let mut spb = PathBuilder::stroke(px(1.35));
            let r = 3.8f32;
            for via in &b.vias {
                let (px_x, px_y) = cam.to_px(via[0] as f32, via[1] as f32, w, h);
                let dpts = [
                    point(px(px_x), px(px_y - r)),
                    point(px(px_x + r), px(px_y)),
                    point(px(px_x), px(px_y + r)),
                    point(px(px_x - r), px(px_y)),
                ];
                for (i, q) in dpts.iter().enumerate() {
                    if i == 0 { fpb.move_to(*q); } else { fpb.line_to(*q); }
                }
                fpb.close();
                for (i, q) in dpts.iter().chain(dpts.first()).enumerate() {
                    if i == 0 { spb.move_to(*q); } else { spb.line_to(*q); }
                }
            }
            if let Ok(path) = fpb.build() {
                corridor_paths.push((path, alpha_col(SUBSTRATE_BG, 0xf2)));
            }
            if let Ok(path) = spb.build() {
                corridor_paths.push((path, alpha_col(if sel { 0xffffff } else { VIA_STROKE }, 0xf5)));
            }
        }
    }

    let mut pill_quads = Vec::with_capacity(pills.len());
    let mut pill_labels = Vec::with_capacity(pills.len());
    for pill in &pills {
        let badge_bounds = Bounds::new(
            point(px(pill.cx - pill.pw * 0.5), px(pill.cy - pill.ph * 0.5)),
            size(px(pill.pw), px(pill.ph)),
        );
        pill_quads.push((
            badge_bounds,
            alpha_col(BADGE_BG, if pill.sel { 0xf5 } else { 0xc8 }),
            px(if pill.sel { 1.25 } else { 0.0 }),
            alpha_col(0xffffff, if pill.sel { 0xff } else { 0x00 }),
        ));
        if let Some(t) = shape_centered_text(window, &pill.text, 10.5, alpha_col(BADGE_FG, 0xff), pill.cx, pill.cy, true) {
            pill_labels.push(t);
        }
    }

    let mut hud_quad = None;
    let mut hud_labels = Vec::new();
    if let Some(hid) = hover_item {
        let hud_lines = bands
            .iter()
            .find(|b| b.id == hid)
            .map(|b| &b.hud)
            .or_else(|| regions.iter().find(|r| r.id == hid).map(|r| &r.hud))
            .or_else(|| plan.placements.iter().find(|p| p.id == hid).map(|p| &p.hud));
        if let Some((l1, l2)) = hud_lines {
            let max_chars = l1.chars().count().max(l2.chars().count());
            let pw = (max_chars as f32 * 5.9 + 14.0).clamp(54.0, (w - 16.0).max(54.0));
            let ph = if l2.is_empty() { 19.0 } else { 33.0 };
            hud_quad = Some(Bounds::new(point(px(w - pw - 8.0), px(8.0)), size(px(pw), px(ph))));
            if let Some(t) = shape_centered_text(window, l1, 10.0, alpha_col(BADGE_FG, 0xff), w - pw * 0.5 - 8.0, 17.0, true) {
                hud_labels.push(t);
            }
            if !l2.is_empty() {
                if let Some(t) = shape_centered_text(window, l2, 9.0, alpha_col(REFDES_COLOR, 0xee), w - pw * 0.5 - 8.0, 31.0, false) {
                    hud_labels.push(t);
                }
            }
        }
    }

    CachedOverlayScene {
        key,
        placement_quads,
        placement_paths,
        pour_paths,
        pour_labels,
        refdes_labels,
        tag_quads,
        tag_labels,
        guide_paths,
        corridor_paths,
        pill_quads,
        pill_labels,
        hud_quad,
        hud_labels,
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_layer_scene_cached(
    window: &mut Window,
    cx: &mut App,
    bounds: Bounds<Pixels>,
    layer: &str,
    plan: &ParsedPlan,
    base: &CachedBaseScene,
    overlay: &CachedOverlayScene,
    cam: &Camera,
    selected_id: Option<&str>,
    selected_vertex: Option<(&str, usize)>,
    hover: Option<&Hit>,
    draw_preview: Option<(DrawTool, [f64; 4], u32)>,
) {
    let w = f32::from(bounds.size.width).max(1.0);
    let h = f32::from(bounds.size.height).max(1.0);
    let orig = bounds.origin;
    let ox = f32::from(orig.x);
    let oy = f32::from(orig.y);
    let shift = |b: Bounds<Pixels>| Bounds::new(b.origin + orig, b.size);

    window.with_content_mask(Some(ContentMask { bounds }), |window| {
        // 1. Dark PCB substrate background
        window.paint_quad(fill(bounds, rgb(SUBSTRATE_BG)));

        // 2. Board interior fill (#16201d) from Edge.Cuts outline (or bbox fallback)
        if let Some(path) = &base.board_fill_path {
            window.paint_path_at(path, orig, rgb(BOARD_FILL));
        } else if let Some(rect) = base.board_quad {
            window.paint_quad(fill(shift(rect), rgb(BOARD_FILL)));
        }

        // 2.5. Component-group placement regions
        for (rect, col) in &overlay.placement_quads {
            window.paint_quad(fill(shift(*rect), *col));
        }
        for (path, col) in &overlay.placement_paths {
            window.paint_path_at(path, orig, *col);
        }

        // 3. Power plane pours (on this layer, under parts & Edge.Cuts)
        for (path, col) in &overlay.pour_paths {
            window.paint_path_at(path, orig, *col);
        }
        for t in &overlay.pour_labels {
            let _ = t.shaped.paint(t.origin + orig, t.line_height, window, cx);
        }

        // 4. Crisp Edge.Cuts outline (#d4e0db)
        if let Some(path) = &base.edge_path {
            window.paint_path_at(path, orig, alpha_col(EDGE_STROKE, 0xe8));
        }

        // 5. Component courtyard/body outlines
        for rect in &base.part_quads {
            window.paint_quad(fill(shift(*rect), alpha_col(PART_FILL_SIG, 0xb8)));
        }
        if let Some((path, col)) = &base.part_solid_path {
            window.paint_path_at(path, orig, *col);
        }
        if let Some(path) = &base.part_dash_path {
            window.paint_path_at(path, orig, alpha_col(PART_OVERHANG, 0xd8));
        }

        // 6. Collision-free component refdes labels
        for t in &overlay.refdes_labels {
            let _ = t.shaped.paint(t.origin + orig, t.line_height, window, cx);
        }

        // 6.5. Collision-avoiding placement group tag pills
        for (rect, bg, border) in &overlay.tag_quads {
            window.paint_quad(gpui::quad(shift(*rect), px(0.), *bg, px(1.0), *border, BorderStyle::Solid));
        }
        for t in &overlay.tag_labels {
            let _ = t.shaped.paint(t.origin + orig, t.line_height, window, cx);
        }

        // 7. Faint color-tinted signal ratsnest guides
        for (path, col) in &overlay.guide_paths {
            window.paint_path_at(path, orig, *col);
        }

        // 8 & 9. Multi-pass rounded-cap signal bus corridors + diamond vias
        for (path, col) in &overlay.corridor_paths {
            window.paint_path_at(path, orig, *col);
        }

        // 10. Collision-avoiding corridor pills
        for (rect, bg, bw, border) in &overlay.pill_quads {
            window.paint_quad(gpui::quad(shift(*rect), px(0.), *bg, *bw, *border, BorderStyle::Solid));
        }
        for t in &overlay.pill_labels {
            let _ = t.shaped.paint(t.origin + orig, t.line_height, window, cx);
        }

        // 11. Interactive vertex & midpoint handles on selected item (if unlocked)
        if let Some(sel) = selected_id {
            let paint_handles = |pts: &[[f64; 2]], closed: bool, window: &mut Window| {
                let segs = if closed { pts.len() } else { pts.len().saturating_sub(1) };
                for i in 0..segs {
                    let a = pts[i];
                    let b = pts[(i + 1) % pts.len()];
                    let (mx_w, my_w) = ((a[0] + b[0]) * 0.5, (a[1] + b[1]) * 0.5);
                    let (hx, hy) = cam.to_px(mx_w as f32, my_w as f32, w, h);
                    let is_hov = matches!(hover, Some(Hit::Midpoint { id, seg_idx, .. }) if id == sel && *seg_idx == i);
                    let s = if is_hov { 9.0f32 } else { 7.5f32 };
                    let hb = Bounds::new(point(px(ox + hx - s * 0.5), px(oy + hy - s * 0.5)), size(px(s), px(s)));
                    window.paint_quad(gpui::quad(
                        hb,
                        px(0.),
                        alpha_col(BOARD_FILL, 0xe8),
                        px(1.0),
                        alpha_col(if is_hov { HANDLE_ACTIVE } else { 0x94a3b8 }, 0xee),
                        BorderStyle::Solid,
                    ));
                }
                for (i, p) in pts.iter().enumerate() {
                    let (vx, vy) = cam.to_px(p[0] as f32, p[1] as f32, w, h);
                    let is_sel_v = selected_vertex == Some((sel, i));
                    let is_hov_v = matches!(hover, Some(Hit::Vertex { id, idx, .. }) if id == sel && *idx == i);
                    let s = if is_sel_v || is_hov_v { 9.5f32 } else { 7.5f32 };
                    let vb = Bounds::new(point(px(ox + vx - s * 0.5), px(oy + vy - s * 0.5)), size(px(s), px(s)));
                    window.paint_quad(gpui::quad(
                        vb,
                        px(0.),
                        alpha_col(if is_sel_v || is_hov_v { HANDLE_ACTIVE } else { HANDLE_BG }, 0xff),
                        px(1.2),
                        alpha_col(SUBSTRATE_BG, 0xff),
                        BorderStyle::Solid,
                    ));
                }
            };
            for b in plan.bands.iter().filter(|b| b.layer == layer && b.id == sel && !b.locked) {
                paint_handles(&b.pts, false, window);
            }
            for r in plan.regions.iter().filter(|r| r.layer == layer && r.id == sel && !r.locked) {
                paint_handles(&r.outer, true, window);
            }
            for pl in plan.placements.iter().filter(|p| p.id == sel && !p.locked) {
                let bb = pl.bounds;
                let corners = [(bb[0], bb[1]), (bb[2], bb[1]), (bb[2], bb[3]), (bb[0], bb[3])];
                for (ci, (cx_w, cy_w)) in corners.into_iter().enumerate() {
                    let (vx, vy) = cam.to_px(cx_w as f32, cy_w as f32, w, h);
                    let is_hov = matches!(hover, Some(Hit::PlacementHandle { id, corner }) if id == sel && *corner == ci);
                    let s = if is_hov { 9.5f32 } else { 7.5f32 };
                    let vb = Bounds::new(point(px(ox + vx - s * 0.5), px(oy + vy - s * 0.5)), size(px(s), px(s)));
                    window.paint_quad(gpui::quad(
                        vb,
                        px(0.),
                        alpha_col(if is_hov { HANDLE_ACTIVE } else { HANDLE_BG }, 0xff),
                        px(1.2),
                        alpha_col(SUBSTRATE_BG, 0xff),
                        BorderStyle::Solid,
                    ));
                }
            }
        }

        // 11.5. Live draw-box preview when painting a new zone or group
        if let Some((_tool, bb, col)) = draw_preview {
            let (x0, y0) = cam.to_px(bb[0] as f32, bb[1] as f32, w, h);
            let (x1, y1) = cam.to_px(bb[2] as f32, bb[3] as f32, w, h);
            let rx = x0.min(x1);
            let ry = y0.min(y1);
            let rw = (x1 - x0).abs().max(2.0);
            let rh = (y1 - y0).abs().max(2.0);
            window.paint_quad(fill(
                Bounds::new(point(px(ox + rx), px(oy + ry)), size(px(rw), px(rh))),
                alpha_col(col, 0x44),
            ));
            let mut pb = PathBuilder::stroke(px(1.5)).dash_array(&[px(4.0), px(3.0)]);
            for (i, (px_x, px_y)) in [(rx, ry), (rx + rw, ry), (rx + rw, ry + rh), (rx, ry + rh), (rx, ry)].into_iter().enumerate() {
                let q = point(px(ox + px_x), px(oy + px_y));
                if i == 0 { pb.move_to(q); } else { pb.line_to(q); }
            }
            if let Ok(path) = pb.build() {
                window.paint_path(path, alpha_col(col, 0xf5));
            }
        }

        // 12. Subtle top-right hover HUD card
        if let Some(hb) = overlay.hud_quad {
            window.paint_quad(gpui::quad(
                shift(hb),
                px(0.),
                alpha_col(SUBSTRATE_BG, 0xf2),
                px(1.0),
                alpha_col(PART_OVERHANG, 0xee),
                BorderStyle::Solid,
            ));
            for t in &overlay.hud_labels {
                let _ = t.shaped.paint(t.origin + orig, t.line_height, window, cx);
            }
        }
    });
}

fn active_cam(ui: &State, layer: &str, bbox: [f32; 4], w: f32, h: f32) -> Camera {
    let raw = if ui.sync_zoom {
        ui.shared_cam
    } else {
        ui.layer_cams.get(layer).copied()
    };
    match raw {
        Some(c) if c.touched => c,
        _ => Camera::fit(bbox, w, h, 14.0),
    }
}

fn set_cam(ui: &mut State, layer: &str, cam: Camera) {
    if ui.sync_zoom {
        ui.shared_cam = Some(cam);
    } else {
        ui.layer_cams.insert(layer.to_string(), cam);
    }
}

pub fn all_canvas_layers(layers: &[Value], copper_layers: &[Value]) -> Vec<Value> {
    if copper_layers.is_empty() {
        return layers.to_vec();
    }
    let mut out = Vec::with_capacity(copper_layers.len().max(layers.len()));
    let mut seen: HashSet<String> = HashSet::new();
    for cl in copper_layers {
        let Some(name) = cl["layer"].as_str().filter(|s| !s.is_empty()) else { continue };
        seen.insert(name.to_string());
        if let Some(existing) = layers.iter().find(|l| l["layer"].as_str() == Some(name)) {
            out.push(existing.clone());
        } else {
            let idx = cl["index"].as_u64().unwrap_or((out.len() + 1) as u64);
            let title = cl["title"].as_str().filter(|s| !s.is_empty()).map(str::to_string).unwrap_or_else(|| format!("L{idx} · {name}")); // i18n-ok: layer stackup code
            out.push(json!({
                "layer": name,
                "index": idx,
                "title": title,
                "subtitle": cl["subtitle"].as_str().unwrap_or(""),
                "role": cl["role"].as_str().unwrap_or(""),
                "status": "proposed",
                "done": 0,
                "approved": 0,
                "total": 0,
                "items": []
            }));
        }
    }
    for l in layers {
        if let Some(name) = l["layer"].as_str() {
            if !seen.contains(name) {
                out.push(l.clone());
            }
        }
    }
    out
}

pub fn visible_layers(ui: &State, layers: &[Value]) -> Vec<Value> {
    if layers.is_empty() {
        return Vec::new();
    }
    match ui.grid_mode {
        GridMode::All => layers.to_vec(),
        GridMode::Single => {
            let target = ui
                .shown_layers
                .first()
                .filter(|n| layers.iter().any(|l| l["layer"].as_str() == Some(n.as_str())))
                .cloned()
                .or_else(|| default_layer_pair(layers).into_iter().next())
                .or_else(|| layers.first().and_then(|l| l["layer"].as_str().map(str::to_string)));
            target
                .and_then(|t| layers.iter().find(|l| l["layer"].as_str() == Some(t.as_str())).cloned())
                .into_iter()
                .collect()
        }
        GridMode::Pair => {
            let names: Vec<String> = if !ui.shown_layers.is_empty()
                && ui.shown_layers.iter().all(|n| layers.iter().any(|l| l["layer"].as_str() == Some(n.as_str())))
            {
                ui.shown_layers.iter().take(2).cloned().collect()
            } else {
                default_layer_pair(layers)
            };
            let mut out = Vec::new();
            for n in names {
                if let Some(l) = layers.iter().find(|l| l["layer"].as_str() == Some(n.as_str())) {
                    out.push(l.clone());
                }
            }
            if out.is_empty() {
                layers.iter().take(2).cloned().collect()
            } else {
                out
            }
        }
    }
}

pub fn pick_layer_in_grid(ui: &mut State, layer_name: String) {
    if ui.grid_mode == GridMode::Single {
        ui.shown_layers = vec![layer_name];
    } else if ui.grid_mode == GridMode::Pair {
        if !ui.shown_layers.contains(&layer_name) {
            if ui.shown_layers.len() >= 2 {
                ui.shown_layers[1] = layer_name;
            } else {
                ui.shown_layers.push(layer_name);
            }
        }
    } else {
        ui.grid_mode = GridMode::Single;
        ui.shown_layers = vec![layer_name];
    }
}

fn layer_status_badge(l: &Value) -> (String, &'static str) {
    let items = l["items"].as_array().map(|a| a.as_slice()).unwrap_or(&[]);
    let any_blocked = items.iter().any(|i| matches!(i["state"].as_str(), Some("blocked" | "failed")));
    let any_routing = items.iter().any(|i| i["state"] == "routing");
    let any_awaiting = items.iter().any(|i| matches!(i["state"].as_str(), Some("proposed" | "edited")));
    let all_done = !items.is_empty() && items.iter().all(|i| matches!(i["state"].as_str(), Some("routed" | "verified")));
    let all_approved = !items.is_empty() && items.iter().all(|i| matches!(i["state"].as_str(), Some("approved" | "routed" | "verified")));
    if any_blocked { (trs("Blocked"), "bad") }
    else if any_routing { (trs("Routing"), "accent") }
    else if any_awaiting { (trs("Awaiting review"), "warn") }
    else if all_done { (trs("Routed"), "ok") }
    else if all_approved { (trs("Approved"), "accent") }
    else { (trs("Empty"), "dim") }
}

/// Interactive per-layer PCB floorplanner canvas grid view.
pub fn view(app: &mut Backplane, d: &Value, light: bool, cx: &mut Context<Backplane>) -> AnyElement {
    let c = |n: &str| theme::color(light, n);
    let plan = ensure_parsed_plan(app);
    let layers_val = merge_optimistic_into_layers(&d["layers"], &app.screens.mgmt.plan_ui.optimistic);
    let raw_layers = layers_val.as_array().cloned().unwrap_or_default();
    let copper_arr = d["copper_layers"].as_array().map(Vec::as_slice).unwrap_or(&[]);
    let all_layers = all_canvas_layers(&raw_layers, copper_arr);
    let shown = visible_layers(&app.screens.mgmt.plan_ui, &all_layers);

    if app.screens.mgmt.plan_ui.focus.is_none() {
        app.screens.mgmt.plan_ui.focus = Some(cx.focus_handle());
    }
    let focus = app.screens.mgmt.plan_ui.focus.clone().unwrap();

    let two_cols = app.screens.mgmt.panel_w >= SIDE_BY_SIDE_MIN_W && shown.len() > 1;
    let bb = plan.bbox;
    let aspect = ((bb[3] - bb[1]).abs() / (bb[2] - bb[0]).abs().max(1.0)).clamp(0.45, 1.35);
    let avail_card_w = if two_cols {
        (app.screens.mgmt.panel_w - 28.0) * 0.5
    } else {
        (app.screens.mgmt.panel_w - 18.0).max(240.0)
    };
    let canvas_h = if app.screens.mgmt.plan_ui.view_mode == ViewMode::Canvas && shown.len() == 1 {
        (avail_card_w * aspect).clamp(300.0, 560.0)
    } else if app.screens.mgmt.plan_ui.view_mode == ViewMode::Canvas {
        (avail_card_w * aspect).clamp(240.0, 440.0)
    } else {
        (avail_card_w * aspect).clamp(210.0, 380.0)
    };

    let selected_id = app.screens.mgmt.plan_sel.clone();
    let entity = cx.entity();

    let mut cards: Vec<AnyElement> = Vec::with_capacity(shown.len());
    for l in &shown {
        let layer_name = l["layer"].as_str().unwrap_or("").to_string();
        let title = l["title"].as_str().filter(|s| !s.is_empty()).unwrap_or(&layer_name).to_string();
        let subtitle = l["subtitle"].as_str().filter(|s| !s.is_empty()).or_else(|| l["stackup"].as_str()).unwrap_or("").to_string();
        let (st_label, st_tone) = layer_status_badge(l);
        let items = l["items"].as_array().cloned().unwrap_or_default();
        let has_awaiting = items.iter().any(|i| matches!(i["state"].as_str(), Some("proposed" | "edited")));
        let is_power = l["role"] == "power" || (!items.is_empty() && items.iter().all(|i| i["kind"] == "plane"));

        let ln_paint = layer_name.clone();
        let ln_down_l = layer_name.clone();
        let ln_down_r = layer_name.clone();
        let ln_move = layer_name.clone();
        let ln_up = layer_name.clone();
        let ln_wheel = layer_name.clone();
        let focus_down = focus.clone();
        let entity_paint = entity.clone();
        let plan_c = plan.clone();

        let el = canvas(|b, _, _| b, move |_, b, window, cx| {
            let w = f32::from(b.size.width).max(1.0);
            let h = f32::from(b.size.height).max(1.0);
            let has_pours = plan_c.regions.iter().any(|r| r.layer == ln_paint);
            let (cam, sel_id, sv, hov, preview, base_key, overlay_key, base_hit, overlay_hit) =
                entity_paint.update(cx, |app, _| {
                    app.screens.mgmt.plan_ui.card_bounds.insert(ln_paint.clone(), b);
                    let ui = &app.screens.mgmt.plan_ui;
                    let cam = active_cam(ui, &ln_paint, plan_c.bbox, w, h);
                    let hov = ui.hover.as_ref().filter(|(l, _)| l == &ln_paint).map(|(_, h)| h.clone());
                    let sv = ui.selected_vertex.clone();
                    let preview = match &ui.drag {
                        Some((dl, DragAction::DrawBox { tool, start_wx, start_wy, cur_wx, cur_wy })) if dl == &ln_paint => {
                            let col = match tool {
                                DrawTool::PaintZone => rail_color(active_zone_rail(ui), ""),
                                _ => 0x38bdf8,
                            };
                            Some((*tool, [start_wx.min(*cur_wx), start_wy.min(*cur_wy), start_wx.max(*cur_wx), start_wy.max(*cur_wy)], col))
                        }
                        _ => None,
                    };
                    let sel_id = app.screens.mgmt.plan_sel.clone();
                    let size_bits = [w.to_bits(), h.to_bits()];
                    let cam_bits = [cam.cx.to_bits(), cam.cy.to_bits(), cam.scale.to_bits()];
                    let base_key = BaseSceneKey { plan_gen: plan_c.seq, size: size_bits, cam: cam_bits, has_pours };
                    let overlay_key = OverlaySceneKey {
                        plan_gen: plan_c.seq,
                        size: size_bits,
                        cam: cam_bits,
                        sel_id: sel_id.clone(),
                        hover_item: hov.as_ref().map(|h| h.item_id().to_string()),
                    };
                    let cached = ui.scene_cache.get(&ln_paint);
                    let base_hit = cached.and_then(|c| c.base.as_ref()).filter(|c| c.key == base_key).cloned();
                    let overlay_hit = cached.and_then(|c| c.overlay.as_ref()).filter(|c| c.key == overlay_key).cloned();
                    (cam, sel_id, sv, hov, preview, base_key, overlay_key, base_hit, overlay_hit)
                });

            let mut rebuilt = false;
            let base = match base_hit {
                Some(c) => c,
                None => {
                    rebuilt = true;
                    Rc::new(build_base_scene(base_key, &plan_c, &cam, w, h, has_pours))
                }
            };
            let overlay = match overlay_hit {
                Some(c) => c,
                None => {
                    rebuilt = true;
                    Rc::new(build_overlay_scene(
                        window,
                        overlay_key,
                        &ln_paint,
                        &plan_c,
                        &cam,
                        w,
                        h,
                        sel_id.as_deref(),
                        hov.as_ref().map(Hit::item_id),
                    ))
                }
            };
            if rebuilt {
                let base_store = base.clone();
                let overlay_store = overlay.clone();
                entity_paint.update(cx, |app, _| {
                    let cache = &mut app.screens.mgmt.plan_ui.scene_cache;
                    if cache.len() >= 24 && !cache.contains_key(&ln_paint) {
                        cache.clear();
                    }
                    let entry = cache.entry(ln_paint.clone()).or_default();
                    entry.base = Some(base_store);
                    entry.overlay = Some(overlay_store);
                });
            }

            paint_layer_scene_cached(
                window,
                cx,
                b,
                &ln_paint,
                &plan_c,
                &base,
                &overlay,
                &cam,
                sel_id.as_deref(),
                sv.as_ref().map(|(i, idx)| (i.as_str(), *idx)),
                hov.as_ref(),
                preview,
            );
        }).size_full();

        let ln_cursor = layer_name.clone();
        let canvas_box = div()
            .id(SharedString::from(format!("plan-card-canvas-{layer_name}")))
            .w_full()
            .h(px(canvas_h))
            .bg(rgb(SUBSTRATE_BG))
            .cursor(if app.screens.mgmt.plan_ui.hover.as_ref().map_or(false, |(l, h)| l == &ln_cursor && matches!(h, Hit::Vertex { .. } | Hit::Midpoint { .. })) {
                CursorStyle::PointingHand
            } else {
                CursorStyle::Crosshair
            })
            .child(el)
            .on_mouse_down(MouseButton::Left, cx.listener(move |this, e: &MouseDownEvent, window, cx| {
                window.focus(&focus_down);
                handle_left_down(this, &ln_down_l, e, cx);
            }))
            .on_mouse_down(MouseButton::Right, cx.listener(move |this, e: &MouseDownEvent, _, cx| {
                handle_right_down(this, &ln_down_r, e, cx);
            }))
            .on_mouse_move(cx.listener(move |this, e: &MouseMoveEvent, _, cx| {
                handle_mouse_move(this, &ln_move, e, cx);
            }))
            .on_mouse_up(MouseButton::Left, cx.listener(move |this, e: &MouseUpEvent, _, cx| {
                handle_left_up(this, &ln_up, e, cx);
            }))
            .on_mouse_up_out(MouseButton::Left, cx.listener(|this, _, _, cx| {
                match this.screens.mgmt.plan_ui.drag.take() {
                    Some((_l, DragAction::Vertex { id, is_plane, .. })) => {
                        commit_optimistic_geometry(this, &id, is_plane, cx);
                    }
                    Some((_l, DragAction::PlacementMove { id, .. } | DragAction::PlacementResize { id, .. })) => {
                        commit_optimistic_placement(this, &id, cx);
                    }
                    _ => {}
                }
                this.screens.mgmt.plan_ui.drag = None;
                this.screens.mgmt.plan_ui.down_pos = None;
                cx.notify();
            }))
            .on_scroll_wheel(cx.listener(move |this, e: &ScrollWheelEvent, _, cx| {
                handle_wheel(this, &ln_wheel, e, cx);
            }));

        let ln_ok = layer_name.clone();
        let ln_no = layer_name.clone();
        let mut head = div()
            .flex_shrink_0()
            .flex()
            .flex_col()
            .gap(px(2.))
            .px_2()
            .py(px(5.))
            .bg(c("panel"))
            .border_b_1()
            .border_color(c("line"))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(div().w(px(3.)).h(px(14.)).bg(c(if is_power { "warn" } else { "accent" })))
                    .child(div().flex_1().min_w_0().overflow_hidden().whitespace_nowrap().text_ellipsis().font_weight(FontWeight::BOLD).text_size(crate::scale::tpx(12.)).text_color(c("text")).child(title))
                    .when(!items.is_empty(), |hdr| {
                        let st_col = if matches!(st_tone, "bad" | "warn" | "accent" | "ok") && st_tone != "dim" {
                            if st_tone == "warn" { "dim" } else { st_tone }
                        } else {
                            "faint"
                        };
                        hdr.child(div().text_size(crate::scale::tpx(10.)).text_color(c(st_col)).child(st_label))
                    })
                    .when(has_awaiting, |hdr| {
                        let lo = ln_ok.clone();
                        let ln = ln_no.clone();
                        hdr.child(small_btn(cx, light, format!("mgmt:plan:card-ok:{ln_ok}"), "✓".into(), false, move |a, cx| mgmt_plan::approve(a, &lo, &[], true, cx))) // i18n-ok: a mark
                            .child(small_btn(cx, light, format!("mgmt:plan:card-no:{ln_no}"), "✗".into(), false, move |a, cx| mgmt_plan::approve(a, &ln, &[], false, cx))) // i18n-ok: a mark
                    }),
            );
        if !subtitle.is_empty() {
            head = head.child(div().text_size(crate::scale::tpx(10.)).text_color(c("dim")).overflow_hidden().whitespace_nowrap().text_ellipsis().child(subtitle));
        }

        // Power rail legend footer for power layers
        let mut card = div()
            .flex_shrink_0()
            .flex()
            .flex_col()
            .border_1()
            .border_color(c("line"))
            .bg(c("panel"))
            .child(head)
            .child(canvas_box);

        let regions_on_layer: Vec<&ParsedRegion> = plan.regions.iter().filter(|r| r.layer == layer_name).collect();
        if !regions_on_layer.is_empty() {
            let mut legend = div()
                .flex_shrink_0()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(5.))
                .px_2()
                .py(px(5.))
                .bg(c("panel"))
                .border_t_1()
                .border_color(c("line"));
            // Deduplicate multi-island rails in the legend (e.g. `VBUS ×5`) while preserving order.
            let mut grouped: Vec<(String, u32, Vec<String>)> = Vec::new();
            for r in regions_on_layer {
                if let Some(existing) = grouped.iter_mut().find(|(n, _, _)| n == &r.rail_net) {
                    existing.2.push(r.id.clone());
                } else {
                    grouped.push((r.rail_net.clone(), r.legend_col, vec![r.id.clone()]));
                }
            }
            for (net, col, rids) in grouped {
                let is_sel = selected_id.as_deref().is_some_and(|s| rids.iter().any(|x| x == s));
                let (clean_net, sheet) = format_net_name(&net);
                let lbl = if rids.len() > 1 { format!("{clean_net} ×{}", rids.len()) } else { clean_net }; // i18n-ok: rail name + island count
                let first_rid = rids[0].clone();
                let rids_c = rids.clone();
                legend = legend.child(
                    div()
                        .id(SharedString::from(format!("plan-legend-{layer_name}-{first_rid}")))
                        .flex()
                        .items_center()
                        .gap(px(4.))
                        .px(px(5.))
                        .py(px(2.))
                        .cursor_pointer()
                        .border_1()
                        .border_color(if is_sel { c("accent") } else { c("line") })
                        .bg(if is_sel { c("raise") } else { c("bg") })
                        .hover(|s| s.bg(c("raise")))
                        .child(div().size(px(8.)).bg(rgb(col)))
                        .child(div().text_size(crate::scale::tpx(10.)).font(mono_font()).text_color(c(if is_sel { "text" } else { "dim" })).child(lbl))
                        .when(!sheet.is_empty(), |el| el.child(div().text_size(crate::scale::tpx(9.)).font(mono_font()).text_color(c("faint")).child(sheet)))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let cur_idx = this.screens.mgmt.plan_sel.as_deref().and_then(|s| rids_c.iter().position(|x| x == s));
                            let next_id = rids_c[cur_idx.map_or(0, |i| (i + 1) % rids_c.len())].clone();
                            this.screens.mgmt.plan_sel = Some(next_id.clone());
                            mgmt_plan::send(this, "plan.focus", json!({"id": next_id}), cx);
                        })),
                );
            }
            card = card.child(legend);
        }

        cards.push(card.into_any_element());
    }

    // Build 1-col or 2-col layout
    let mut grid = div()
        .id("plan-canvas-grid")
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        .p(px(6.))
        .flex()
        .flex_col()
        .gap(px(8.));

    if two_cols {
        let mut iter = cards.into_iter();
        while let Some(a) = iter.next() {
            let mut row = div().w_full().flex().items_start().gap(px(8.)).child(div().flex_1().min_w_0().child(a));
            if let Some(b) = iter.next() {
                row = row.child(div().flex_1().min_w_0().child(b));
            } else {
                row = row.child(div().flex_1().min_w_0());
            }
            grid = grid.child(row);
        }
    } else {
        for card in cards {
            grid = grid.child(card);
        }
    }

    div()
        .id("plan-canvas-root")
        .track_focus(&focus)
        .key_context("PlanCanvas") // i18n-ok: key context id
        .size_full()
        .flex()
        .flex_col()
        .min_h_0()
        .bg(c("bg"))
        .on_key_down(cx.listener(|this, e: &KeyDownEvent, _, cx| {
            handle_key_down(this, e, cx);
        }))
        .child(grid)
        .into_any_element()
}

fn small_btn(cx: &mut Context<Backplane>, light: bool, id: String, label: String, primary: bool, on: impl Fn(&mut Backplane, &mut Context<Backplane>) + 'static) -> AnyElement {
    let c = |n: &str| theme::color(light, n);
    div()
        .id(SharedString::from(id))
        .h(crate::scale::tpx(18.))
        .px(px(6.))
        .flex()
        .items_center()
        .cursor_pointer()
        .border_1()
        .text_size(crate::scale::tpx(10.))
        .when(primary, |d| d.bg(c("accent")).border_color(c("accent")).text_color(c("on-accent")))
        .when(!primary, |d| d.bg(c("raise")).border_color(c("line")).text_color(c("text")).hover(|s| s.bg(c("line"))))
        .child(label)
        .on_click(cx.listener(move |this, _, _, cx| { on(this, cx); cx.notify(); }))
        .into_any_element()
}

fn canvas_hit_at(app: &mut Backplane, layer: &str, abs_x: f32, abs_y: f32) -> Option<(Bounds<Pixels>, Camera, Option<Hit>, f32, f32)> {
    let b = app.screens.mgmt.plan_ui.card_bounds.get(layer).copied()?;
    let w = f32::from(b.size.width).max(1.0);
    let h = f32::from(b.size.height).max(1.0);
    let lx = abs_x - f32::from(b.origin.x);
    let ly = abs_y - f32::from(b.origin.y);
    let plan = ensure_parsed_plan(app);
    let cam = active_cam(&app.screens.mgmt.plan_ui, layer, plan.bbox, w, h);
    let hit = hit_test_parsed(&plan, layer, app.screens.mgmt.plan_sel.as_deref(), &cam, w, h, lx, ly);
    Some((b, cam, hit, lx, ly))
}

fn handle_left_down(app: &mut Backplane, layer: &str, e: &MouseDownEvent, cx: &mut Context<Backplane>) {
    let (ax, ay) = (f32::from(e.position.x), f32::from(e.position.y));
    let Some((b, cam, hit, lx, ly)) = canvas_hit_at(app, layer, ax, ay) else { return };
    app.screens.mgmt.plan_ui.down_pos = Some((ax, ay));
    let w = f32::from(b.size.width).max(1.0);
    let h = f32::from(b.size.height).max(1.0);

    let tool = app.screens.mgmt.plan_ui.draw_tool;
    if tool != DrawTool::Select {
        let (wx, wy) = cam.to_world(lx, ly, w, h);
        app.screens.mgmt.plan_ui.drag = Some((
            layer.to_string(),
            DragAction::DrawBox { tool, start_wx: wx as f64, start_wy: wy as f64, cur_wx: wx as f64, cur_wy: wy as f64 },
        ));
        cx.notify();
        return;
    }

    match hit {
        Some(Hit::PlacementHandle { id, corner }) => {
            let plan = ensure_parsed_plan(app);
            if let Some(pl) = plan.placements.iter().find(|p| p.id == id) {
                app.screens.mgmt.plan_sel = Some(id.clone());
                app.screens.mgmt.plan_ui.selected_vertex = None;
                app.screens.mgmt.plan_ui.drag = Some((layer.to_string(), DragAction::PlacementResize { id, corner, orig_bounds: pl.bounds }));
            }
        }
        Some(Hit::Vertex { id, is_plane, idx }) => {
            app.screens.mgmt.plan_sel = Some(id.clone());
            app.screens.mgmt.plan_ui.selected_vertex = Some((id.clone(), idx));
            app.screens.mgmt.plan_ui.drag = Some((layer.to_string(), DragAction::Vertex { id, is_plane, idx }));
        }
        Some(Hit::Midpoint { id, is_plane, seg_idx, pos }) => {
            let plan = ensure_parsed_plan(app);
            let pts: &[ [f64; 2] ] = if is_plane {
                plan.regions.iter().find(|r| r.id == id).map(|r| r.outer.as_slice()).unwrap_or(&[])
            } else {
                plan.bands.iter().find(|b| b.id == id).map(|b| b.pts.as_slice()).unwrap_or(&[])
            };
            let new_pts = insert_vertex(pts, seg_idx, pos, is_plane);
            let inserted_idx = if is_plane && seg_idx + 1 >= pts.len() { new_pts.len() - 1 } else { (seg_idx + 1).min(new_pts.len() - 1) };
            let field_key = if is_plane { "outline" } else { "path" };
            apply_optimistic(app, &id, json!({ field_key: pts_to_val(&new_pts) }));
            app.screens.mgmt.plan_sel = Some(id.clone());
            app.screens.mgmt.plan_ui.selected_vertex = Some((id.clone(), inserted_idx));
            app.screens.mgmt.plan_ui.drag = Some((layer.to_string(), DragAction::Vertex { id, is_plane, idx: inserted_idx }));
        }
        Some(Hit::Placement { id }) => {
            let plan = ensure_parsed_plan(app);
            app.screens.mgmt.plan_sel = Some(id.clone());
            app.screens.mgmt.plan_ui.selected_vertex = None;
            if let Some(pl) = plan.placements.iter().find(|p| p.id == id) {
                if !pl.locked {
                    let (wx, wy) = cam.to_world(lx, ly, w, h);
                    app.screens.mgmt.plan_ui.drag = Some((
                        layer.to_string(),
                        DragAction::PlacementMove { id, start_wx: wx as f64, start_wy: wy as f64, orig_bounds: pl.bounds },
                    ));
                } else {
                    app.screens.mgmt.plan_ui.drag = Some((layer.to_string(), DragAction::Pan { last_x: lx, last_y: ly }));
                }
            }
        }
        Some(Hit::Band { id } | Hit::Region { id }) => {
            app.screens.mgmt.plan_sel = Some(id.clone());
            app.screens.mgmt.plan_ui.selected_vertex = None;
            app.screens.mgmt.plan_ui.drag = Some((layer.to_string(), DragAction::Pan { last_x: lx, last_y: ly }));
            let _ = cam; let _ = w; let _ = h;
        }
        None => {
            app.screens.mgmt.plan_ui.selected_vertex = None;
            app.screens.mgmt.plan_ui.drag = Some((layer.to_string(), DragAction::Pan { last_x: lx, last_y: ly }));
        }
    }
    cx.notify();
}

fn handle_right_down(app: &mut Backplane, layer: &str, e: &MouseDownEvent, cx: &mut Context<Backplane>) {
    let (ax, ay) = (f32::from(e.position.x), f32::from(e.position.y));
    let Some((_b, _cam, Some(Hit::Vertex { id, is_plane, idx }), _, _)) = canvas_hit_at(app, layer, ax, ay) else { return };
    let plan = ensure_parsed_plan(app);
    let pts: &[[f64; 2]] = if is_plane {
        plan.regions.iter().find(|r| r.id == id).map(|r| r.outer.as_slice()).unwrap_or(&[])
    } else {
        plan.bands.iter().find(|b| b.id == id).map(|b| b.pts.as_slice()).unwrap_or(&[])
    };
    if let Some(new_pts) = remove_vertex(pts, idx, is_plane) {
        let key = if is_plane { "outline" } else { "path" };
        app.screens.mgmt.plan_ui.selected_vertex = None;
        commit_item_fields(app, &id, json!({ key: pts_to_val(&new_pts) }), cx);
    }
}

fn handle_mouse_move(app: &mut Backplane, layer: &str, e: &MouseMoveEvent, cx: &mut Context<Backplane>) {
    let (ax, ay) = (f32::from(e.position.x), f32::from(e.position.y));
    let drag_copy = app.screens.mgmt.plan_ui.drag.clone();
    if let Some((drag_layer, action)) = drag_copy {
        if drag_layer == layer && e.dragging() {
            let Some(b) = app.screens.mgmt.plan_ui.card_bounds.get(layer).copied() else { return };
            let w = f32::from(b.size.width).max(1.0);
            let h = f32::from(b.size.height).max(1.0);
            let lx = ax - f32::from(b.origin.x);
            let ly = ay - f32::from(b.origin.y);
            let plan = ensure_parsed_plan(app);
            match action {
                DragAction::Pan { last_x, last_y } => {
                    let cur = active_cam(&app.screens.mgmt.plan_ui, layer, plan.bbox, w, h);
                    let next = cur.pan(lx - last_x, ly - last_y);
                    set_cam(&mut app.screens.mgmt.plan_ui, layer, next);
                    app.screens.mgmt.plan_ui.drag = Some((drag_layer, DragAction::Pan { last_x: lx, last_y: ly }));
                    cx.notify();
                    return;
                }
                DragAction::Vertex { id, is_plane, idx } => {
                    let cam = active_cam(&app.screens.mgmt.plan_ui, layer, plan.bbox, w, h);
                    let (wx, wy) = cam.to_world(lx, ly, w, h);
                    let mut pts = if is_plane {
                        plan.regions.iter().find(|r| r.id == id).map(|r| r.outer.clone()).unwrap_or_default()
                    } else {
                        plan.bands.iter().find(|b| b.id == id).map(|b| b.pts.clone()).unwrap_or_default()
                    };
                    if let Some(slot) = pts.get_mut(idx) {
                        *slot = [wx as f64, wy as f64];
                        let key = if is_plane { "outline" } else { "path" };
                        apply_optimistic(app, &id, json!({ key: pts_to_val(&pts) }));
                        cx.notify();
                    }
                    return;
                }
                DragAction::PlacementMove { id, start_wx, start_wy, orig_bounds } => {
                    let cam = active_cam(&app.screens.mgmt.plan_ui, layer, plan.bbox, w, h);
                    let (wx, wy) = cam.to_world(lx, ly, w, h);
                    let dx = wx as f64 - start_wx;
                    let dy = wy as f64 - start_wy;
                    let nb = [
                        ((orig_bounds[0] + dx) * 1000.0).round() / 1000.0,
                        ((orig_bounds[1] + dy) * 1000.0).round() / 1000.0,
                        ((orig_bounds[2] + dx) * 1000.0).round() / 1000.0,
                        ((orig_bounds[3] + dy) * 1000.0).round() / 1000.0,
                    ];
                    apply_optimistic(app, &id, json!({ "bounds": nb }));
                    cx.notify();
                    return;
                }
                DragAction::PlacementResize { id, corner, orig_bounds } => {
                    let cam = active_cam(&app.screens.mgmt.plan_ui, layer, plan.bbox, w, h);
                    let (wx, wy) = cam.to_world(lx, ly, w, h);
                    let nb = resize_bounds(orig_bounds, corner, wx as f64, wy as f64);
                    apply_optimistic(app, &id, json!({ "bounds": nb }));
                    cx.notify();
                    return;
                }
                DragAction::DrawBox { tool, start_wx, start_wy, .. } => {
                    let cam = active_cam(&app.screens.mgmt.plan_ui, layer, plan.bbox, w, h);
                    let (wx, wy) = cam.to_world(lx, ly, w, h);
                    app.screens.mgmt.plan_ui.drag = Some((
                        drag_layer,
                        DragAction::DrawBox { tool, start_wx, start_wy, cur_wx: wx as f64, cur_wy: wy as f64 },
                    ));
                    cx.notify();
                    return;
                }
            }
        }
    }

    if let Some((_b, _cam, hit, lx, ly)) = canvas_hit_at(app, layer, ax, ay) {
        let next = hit.map(|h| (layer.to_string(), h));
        if app.screens.mgmt.plan_ui.hover != next {
            app.screens.mgmt.plan_ui.hover = next;
            app.screens.mgmt.plan_ui.hover_px = Some((lx, ly));
            cx.notify();
        }
    }
}

fn commit_optimistic_geometry(app: &mut Backplane, id: &str, is_plane: bool, cx: &mut Context<Backplane>) {
    let key = if is_plane { "outline" } else { "path" };
    if let Some(pts) = app.screens.mgmt.plan_ui.optimistic.get(id).and_then(|p| p.get(key)).cloned() {
        commit_item_fields(app, id, json!({ key: pts }), cx);
    }
}

fn commit_optimistic_placement(app: &mut Backplane, id: &str, cx: &mut Context<Backplane>) {
    if let Some(bounds) = app.screens.mgmt.plan_ui.optimistic.get(id).and_then(|p| p.get("bounds")).cloned() {
        commit_item_fields(app, id, json!({ "bounds": bounds }), cx);
    }
}

pub fn delete_item(app: &mut Backplane, id: &str, cx: &mut Context<Backplane>) {
    apply_optimistic(app, id, json!({ "__deleted": true }));
    let mut payload = json!({"ops": [{"op": "delete", "id": id}]});
    if let Some(b) = app.screens.mgmt.data_ref("plan")["revision"].as_u64() {
        payload["base"] = json!(b);
    }
    if app.screens.mgmt.plan_sel.as_deref() == Some(id) {
        app.screens.mgmt.plan_sel = None;
    }
    mgmt_plan::send(app, "plan.update", payload, cx);
}

fn handle_left_up(app: &mut Backplane, layer: &str, e: &MouseUpEvent, cx: &mut Context<Backplane>) {
    let (ax, ay) = (f32::from(e.position.x), f32::from(e.position.y));
    let down = app.screens.mgmt.plan_ui.down_pos.take();
    let drag = app.screens.mgmt.plan_ui.drag.take();
    match drag {
        Some((_, DragAction::Vertex { id, is_plane, .. })) => {
            commit_optimistic_geometry(app, &id, is_plane, cx);
            return;
        }
        Some((_, DragAction::PlacementMove { id, .. } | DragAction::PlacementResize { id, .. })) => {
            if let Some((dx, dy)) = down {
                if (dx - ax).hypot(dy - ay) >= 2.0 {
                    commit_optimistic_placement(app, &id, cx);
                    return;
                }
            }
            cx.notify();
            return;
        }
        Some((dl, DragAction::DrawBox { tool, start_wx, start_wy, cur_wx, cur_wy })) => {
            let x0 = (start_wx.min(cur_wx) * 1000.0).round() / 1000.0;
            let y0 = (start_wy.min(cur_wy) * 1000.0).round() / 1000.0;
            let x1 = (start_wx.max(cur_wx) * 1000.0).round() / 1000.0;
            let y1 = (start_wy.max(cur_wy) * 1000.0).round() / 1000.0;
            if (x1 - x0).abs() >= 1.5 && (y1 - y0).abs() >= 1.5 {
                let plan = ensure_parsed_plan(app);
                let rev = app.screens.mgmt.data_ref("plan")["revision"].as_u64();
                let mut payload = match tool {
                    DrawTool::AddGroup => {
                        let n = plan.placements.len() + 1;
                        let parts: Vec<String> = plan
                            .parts
                            .iter()
                            .filter(|p| {
                                if p.r.is_empty() { return false }
                                let cx_p = (p.b[0] as f64 + p.b[2] as f64) * 0.5;
                                let cy_p = (p.b[1] as f64 + p.b[3] as f64) * 0.5;
                                cx_p >= x0 && cx_p <= x1 && cy_p >= y0 && cy_p <= y1
                            })
                            .map(|p| p.r.clone())
                            .collect();
                        let name = parts.first().map(|r| format!("{r} group")).unwrap_or_else(|| format!("Group {n}")); // i18n-ok: auto group name
                        let col = format!("#{:06x}", PLACEMENT_PALETTE[n % PLACEMENT_PALETTE.len()]);
                        json!({"ops": [{"op": "add", "kind": "placement", "item": {
                            "name": name, "parts": parts, "bounds": [x0, y0, x1, y1], "color": col
                        }}]})
                    }
                    DrawTool::PaintZone => {
                        let rail = active_zone_rail(&app.screens.mgmt.plan_ui);
                        let col = format!("#{:06x}", rail_color(rail, ""));
                        let ts = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(1, |x| x.as_millis() % 100_000);
                        let pid = format!("p_ui_{ts}");
                        json!({"ops": [{"op": "add", "kind": "plane", "item": {
                            "id": pid, "net": rail, "layer": dl, "color": col, "status": "proposed",
                            "outline": [[x0, y0], [x1, y0], [x1, y1], [x0, y1]]
                        }}]})
                    }
                    DrawTool::Select => json!({}),
                };
                if payload["ops"].is_array() {
                    if let Some(b) = rev {
                        payload["base"] = json!(b);
                    }
                    app.screens.mgmt.plan_ui.draw_tool = DrawTool::Select;
                    mgmt_plan::send(app, "plan.update", payload, cx);
                    return;
                }
            }
            cx.notify();
            return;
        }
        _ => {}
    }
    if e.click_count >= 2 {
        app.screens.mgmt.plan_ui.fit_all();
        cx.notify();
        return;
    }
    if let Some((dx, dy)) = down {
        if (dx - ax).hypot(dy - ay) < 4.5 {
            if let Some((_b, _cam, hit, _, _)) = canvas_hit_at(app, layer, ax, ay) {
                match hit {
                    Some(Hit::Band { id } | Hit::Region { id }) => {
                        app.screens.mgmt.plan_sel = Some(id.clone());
                        mgmt_plan::send(app, "plan.focus", json!({"id": id}), cx);
                    }
                    Some(Hit::Placement { id }) => {
                        app.screens.mgmt.plan_sel = Some(id);
                        cx.notify();
                    }
                    None => {
                        app.screens.mgmt.plan_sel = None;
                        cx.notify();
                    }
                    _ => {}
                }
            }
        }
    }
}

fn handle_wheel(app: &mut Backplane, layer: &str, e: &ScrollWheelEvent, cx: &mut Context<Backplane>) {
    let Some(b) = app.screens.mgmt.plan_ui.card_bounds.get(layer).copied() else { return };
    let w = f32::from(b.size.width).max(1.0);
    let h = f32::from(b.size.height).max(1.0);
    let mx = f32::from(e.position.x - b.origin.x);
    let my = f32::from(e.position.y - b.origin.y);
    let plan = ensure_parsed_plan(app);
    let cur = active_cam(&app.screens.mgmt.plan_ui, layer, plan.bbox, w, h);
    let (lines, _x, y) = crate::mousecfg::delta(&e.delta);
    let dy = if lines { y * 16.0 } else { y };
    let factor = (1.0 + dy * 0.002).clamp(0.65, 1.55);
    let next = cur.zoom(factor, mx, my, w, h);
    set_cam(&mut app.screens.mgmt.plan_ui, layer, next);
    cx.notify();
}

fn handle_key_down(app: &mut Backplane, e: &KeyDownEvent, cx: &mut Context<Backplane>) {
    let key = e.keystroke.key.as_str();
    match key {
        "0" | "home" => {
            app.screens.mgmt.plan_ui.fit_all();
            cx.notify();
            return;
        }
        "escape" => {
            if app.screens.mgmt.plan_ui.draw_tool != DrawTool::Select {
                app.screens.mgmt.plan_ui.draw_tool = DrawTool::Select;
                app.screens.mgmt.plan_ui.drag = None;
                cx.notify();
                return;
            }
            app.screens.mgmt.plan_sel = None;
            app.screens.mgmt.plan_ui.selected_vertex = None;
            cx.notify();
            return;
        }
        _ => {}
    }
    let Some(sel_id) = app.screens.mgmt.plan_sel.clone() else { return };
    let plan = ensure_parsed_plan(app);
    if let Some(pl) = plan.placements.iter().find(|p| p.id == sel_id) {
        let locked = pl.locked;
        match key {
            "l" => commit_item_fields(app, &sel_id, json!({"locked": !locked}), cx),
            "delete" | "backspace" if !locked => delete_item(app, &sel_id, cx),
            _ => {}
        }
        return;
    }
    let mut locked = false;
    let mut width = 1.5f64;
    let mut is_corridor = false;
    if let Some(b) = plan.bands.iter().find(|b| b.id == sel_id) {
        locked = b.locked;
        width = b.width;
        is_corridor = true;
    } else if let Some(r) = plan.regions.iter().find(|r| r.id == sel_id) {
        locked = r.locked;
        is_corridor = false;
    } else {
        let d = app.screens.mgmt.data_ref("plan");
        let patch = app.screens.mgmt.plan_ui.optimistic.get(&sel_id);
        for l in d["layers"].as_array().into_iter().flatten() {
            for it in l["items"].as_array().into_iter().flatten() {
                if it["id"] == sel_id {
                    locked = patched_field(it, patch, "locked") == &Value::Bool(true);
                    is_corridor = it["kind"] == "corridor";
                    if let Some(w) = patched_field(it, patch, "width").as_f64() {
                        width = w;
                    }
                }
            }
        }
    }
    match key {
        "a" => mgmt_plan::approve(app, "", &[sel_id], true, cx),
        "r" => mgmt_plan::approve(app, "", &[sel_id], false, cx),
        "l" => commit_item_fields(app, &sel_id, json!({"locked": !locked}), cx),
        "w" if is_corridor && !locked => {
            let delta = if e.keystroke.modifiers.shift { -0.25 } else { 0.25 };
            let nw = ((width + delta).clamp(0.15, 25.0) * 100.0).round() / 100.0;
            commit_item_fields(app, &sel_id, json!({"width": nw}), cx);
        }
        "delete" | "backspace" if !locked => {
            if let Some((vid, idx)) = app.screens.mgmt.plan_ui.selected_vertex.clone() {
                if vid == sel_id {
                    let is_plane = !is_corridor;
                    let pts: &[[f64; 2]] = if is_plane {
                        plan.regions.iter().find(|r| r.id == sel_id).map(|r| r.outer.as_slice()).unwrap_or(&[])
                    } else {
                        plan.bands.iter().find(|b| b.id == sel_id).map(|b| b.pts.as_slice()).unwrap_or(&[])
                    };
                    if let Some(new_pts) = remove_vertex(pts, idx, is_plane) {
                        let fk = if is_plane { "outline" } else { "path" };
                        app.screens.mgmt.plan_ui.selected_vertex = None;
                        commit_item_fields(app, &sel_id, json!({ fk: pts_to_val(&new_pts) }), cx);
                    }
                }
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::prelude::v1::test;

    #[test]
    fn polyline_midpoint_handles_variable_segments() {
        assert_eq!(polyline_midpoint(&[]), None);
        assert_eq!(polyline_midpoint(&[[5.0, 6.0]]), Some([5.0, 6.0]));
        // 10mm horizontal + 30mm vertical => midpoint at total=20mm => (10, 10)
        let m = polyline_midpoint(&[[0.0, 0.0], [10.0, 0.0], [10.0, 30.0]]).unwrap();
        assert!((m[0] - 10.0).abs() < 1e-6 && (m[1] - 10.0).abs() < 1e-6);
    }

    #[test]
    fn hit_test_prioritizes_vertices_midpoints_bands_then_regions_with_holes() {
        let cam = Camera::fit([0.0, 0.0, 100.0, 100.0], 200.0, 200.0, 0.0);
        // scale is 2.0 px/mm, center=(50,50) -> (100,100)
        let bands = vec![json!({
            "id": "c1", "layer": "In1.Cu", "width": 4.0, "locked": false,
            "path": [[10.0, 50.0], [90.0, 50.0]]
        })];
        let regions = vec![json!({
            "id": "p1", "layer": "In1.Cu", "locked": false,
            "outline": [[5.0, 5.0], [95.0, 5.0], [95.0, 95.0], [5.0, 95.0]],
            "holes": [[[30.0, 70.0], [45.0, 70.0], [45.0, 85.0], [30.0, 85.0]]]
        })];

        // Hit vertex of selected band c1 at (10,50) -> px(20,100)
        let h_v = hit_test(&bands, &regions, "In1.Cu", Some("c1"), &cam, 200.0, 200.0, 22.0, 101.0);
        assert_eq!(h_v, Some(Hit::Vertex { id: "c1".into(), is_plane: false, idx: 0 }));

        // Hit midpoint handle at (50,50) -> px(100,100)
        let h_m = hit_test(&bands, &regions, "In1.Cu", Some("c1"), &cam, 200.0, 200.0, 100.0, 100.0);
        assert!(matches!(h_m, Some(Hit::Midpoint { ref id, seg_idx: 0, .. }) if id == "c1"));

        // Without c1 selected, hitting (60,50) -> px(120,100) picks Band before Region under it
        let h_b = hit_test(&bands, &regions, "In1.Cu", None, &cam, 200.0, 200.0, 120.0, 100.0);
        assert_eq!(h_b, Some(Hit::Band { id: "c1".into() }));

        // Hit region at (15,20) -> px(30,40)
        let h_r = hit_test(&bands, &regions, "In1.Cu", None, &cam, 200.0, 200.0, 30.0, 40.0);
        assert_eq!(h_r, Some(Hit::Region { id: "p1".into() }));

        // Hole inside region at (38,78) -> px(76,156) yields None
        let h_hole = hit_test(&bands, &regions, "In1.Cu", None, &cam, 200.0, 200.0, 76.0, 156.0);
        assert_eq!(h_hole, None);
    }

    #[test]
    fn vertex_insertion_and_removal_enforces_minimum_counts() {
        let open = vec![[0.0, 0.0], [10.0, 0.0]];
        assert_eq!(remove_vertex(&open, 0, false), None);
        let open3 = insert_vertex(&open, 0, [5.0, 4.0], false);
        assert_eq!(open3, vec![[0.0, 0.0], [5.0, 4.0], [10.0, 0.0]]);
        assert_eq!(remove_vertex(&open3, 1, false), Some(open));

        let tri = vec![[0.0, 0.0], [10.0, 0.0], [10.0, 10.0]];
        assert_eq!(remove_vertex(&tri, 0, true), None);
        let quad = insert_vertex(&tri, 2, [0.0, 10.0], true);
        assert_eq!(quad.len(), 4);
        assert_eq!(quad[3], [0.0, 10.0]);
    }

    #[test]
    fn default_pair_picks_busiest_signal_and_power_layers() {
        let layers = vec![
            json!({"layer": "F.Cu", "role": "signal", "items": [{"kind": "corridor"}]}),
            json!({"layer": "In1.Cu", "role": "power", "items": []}),
            json!({"layer": "In3.Cu", "role": "power", "items": [{"kind": "plane"}, {"kind": "plane"}]}),
            json!({"layer": "In5.Cu", "role": "signal", "items": [{"kind": "corridor"}, {"kind": "corridor"}, {"kind": "corridor"}]}),
        ];
        assert_eq!(default_layer_pair(&layers), vec!["In5.Cu".to_string(), "In3.Cu".to_string()]);
    }

    #[test]
    fn layout_labels_avoids_overlapping_boxes_and_keeps_pinned_first() {
        let cam = Camera::fit([0.0, 0.0, 100.0, 100.0], 400.0, 400.0, 0.0);
        let parts = vec![
            json!({"r": "U_BIG", "b": [20.0, 20.0, 40.0, 40.0], "o": false}),
            json!({"r": "R_OVERLAP", "b": [26.0, 26.0, 34.0, 34.0], "o": false}),
            json!({"r": "TINY", "b": [60.0, 60.0, 61.0, 61.0], "o": false}),
            json!({"r": "U2", "b": [70.0, 70.0, 85.0, 85.0], "o": false}),
        ];
        let placed = layout_labels(&parts, &cam, 400.0, 400.0, &[]);
        let names: Vec<&str> = placed.iter().map(|p| p.text.as_str()).collect();
        assert!(names.contains(&"U_BIG"));
        assert!(names.contains(&"U2"));
        assert!(!names.contains(&"R_OVERLAP"));
        assert!(!names.contains(&"TINY"));
    }

    #[test]
    fn rail_and_bus_palette_assignment() {
        assert_eq!(rail_color("+3V3", "#5a7a9a"), 0xf59e0b);
        assert_eq!(rail_color("+1V8", ""), 0xc084fc);
        assert_eq!(rail_color("+5V", "#123456"), 0x123456);
        assert_eq!(bus_color("USB_DP", "#14b8a6"), 0x14b8a6);
    }

    #[test]
    fn board_hydration_unwraps_result_and_all_layers_includes_empty_copper() {
        assert!(unwrap_board_panel(&json!({"t": "reply", "ok": false, "error": "nope"})).is_none());
        let wrapped = json!({"t": "reply", "ok": true, "result": {"pro": "/p/a.kicad_pro", "panel": {"revision": 4, "board": {}, "draw": {}}}});
        assert_eq!(unwrap_board_panel(&wrapped).unwrap()["revision"], 4);
        assert!(accept_hydration_reply(Some(BOARD_TAG_BASE + 1), BOARD_TAG_BASE, "/p/a.kicad_pro", &wrapped).is_none(), "stale tag rejected");
        assert!(accept_hydration_reply(Some(BOARD_TAG_BASE), BOARD_TAG_BASE, "/p/b.kicad_pro", &wrapped).is_none(), "wrong project rejected");
        assert_eq!(accept_hydration_reply(Some(BOARD_TAG_BASE), BOARD_TAG_BASE, "/p/a.kicad_pro", &wrapped).unwrap().0, 4);

        let mut st = State::default();
        st.hydrated_req_pro = "/p/a.kicad_pro".into();
        st.hydrated_req_key = "/p/a.kicad_pro:10".into();
        assert!(record_hydrated_panel(&mut st, "/p/a.kicad_pro", 9, json!({}), json!({})));
        assert_eq!(st.hydrated_req_key, "/p/a.kicad_pro:10", "older reply must not downgrade requested key");
        assert!(!record_hydrated_panel(&mut st, "/p/a.kicad_pro", 8, json!({}), json!({})));
        let direct = json!({"panel": {"revision": 9}});
        assert_eq!(unwrap_board_panel(&direct).unwrap()["revision"], 9);

        let planned = vec![json!({"layer": "F.Cu", "role": "signal", "items": [{"id": "c1", "kind": "corridor"}]})];
        let copper = vec![
            json!({"layer": "F.Cu", "index": 1, "role": "signal", "title": "L1 · TOP", "subtitle": ""}),
            json!({"layer": "In1.Cu", "index": 2, "role": "power", "title": "L2 · GND1", "subtitle": "Faces TOP across 40 µm"}),
        ];
        let merged = all_canvas_layers(&planned, &copper);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[1]["layer"], "In1.Cu");
        assert_eq!(merged[1]["title"], "L2 · GND1");
        assert_eq!(layer_display_title("In1.Cu", &copper, &merged), "L2 · GND1");
        assert_eq!(layer_display_title("B.Cu", &copper, &merged), "B.Cu");
    }

    #[test]
    fn corridor_pills_avoid_overlap_and_pour_label_avoids_holes() {
        let cam = Camera::fit([0.0, 0.0, 100.0, 100.0], 400.0, 400.0, 0.0);
        let b1 = json!({"id": "b1", "name": "SPI", "nets": 4, "path": [[10.0, 50.0], [90.0, 50.0]]});
        let b2 = json!({"id": "b2", "name": "I2C", "nets": 2, "path": [[10.0, 50.0], [90.0, 50.0]]});
        let bands = [&b1, &b2];
        let pills = place_corridor_pills(&bands, &cam, 400.0, 400.0, Some("b1"), None);
        assert_eq!(pills.len(), 2);
        assert_eq!(pills[0].id, "b1");
        assert_eq!(pills[0].text, "SPI · 4");
        assert!(!rects_overlap(&pills[0].rect(0.0), &pills[1].rect(0.0)), "pills must not overlap");

        let parts = vec![json!({"r": "U_BLOCKED", "b": [40.0, 40.0, 60.0, 60.0], "o": false})];
        assert_eq!(layout_labels_avoiding(&parts, &cam, 400.0, 400.0, &[], &[pills[0].rect(0.0)]).len(), 0);

        let outer = vec![[0.0, 0.0], [100.0, 0.0], [100.0, 100.0], [0.0, 100.0]];
        let center_hole = vec![vec![[35.0, 35.0], [65.0, 35.0], [65.0, 65.0], [35.0, 65.0]]];
        let pt = pour_label_point(&outer, &center_hole).unwrap();
        assert!(!point_in_ring(pt[0], pt[1], &center_hole[0]));
        assert!(point_in_ring(pt[0], pt[1], &outer));

        let thin_hole = vec![vec![[2.0, 2.0], [98.0, 2.0], [98.0, 98.0], [2.0, 98.0]]];
        assert_eq!(pour_label_point(&outer, &thin_hole), None, "pour label returns None if no sample avoids holes");

        let crowded: Vec<Value> = (0..8).map(|i| json!({"id": format!("k{i}"), "name": format!("BUS{i}"), "nets": i + 1, "path": [[50.0, 50.0], [51.0, 50.0]]})).collect();
        let crowded_refs: Vec<&Value> = crowded.iter().collect();
        let crowded_pills = place_corridor_pills(&crowded_refs, &cam, 400.0, 400.0, None, None);
        assert!(crowded_pills.len() < 8, "excess overlapping corridor pills suppressed: {}", crowded_pills.len());
        for i in 0..crowded_pills.len() {
            for j in (i + 1)..crowded_pills.len() {
                assert!(!rects_overlap(&crowded_pills[i].rect(0.0), &crowded_pills[j].rect(0.0)));
            }
        }
    }

    #[test]
    fn placement_hit_test_resize_and_part_collection() {
        let cam = Camera::fit([0.0, 0.0, 100.0, 100.0], 200.0, 200.0, 0.0);
        let pls = vec![json!({
            "id": "g1", "name": "MCU", "color": "#38bdf8", "parts": ["U1", "C1"],
            "bounds": [10.0, 10.0, 40.0, 40.0], "locked": false, "state": "proposed"
        })];
        // Interior hit -> Placement
        let h_in = hit_test_full(&[], &[], &pls, "F.Cu", None, &cam, 200.0, 200.0, 50.0, 50.0);
        assert_eq!(h_in, Some(Hit::Placement { id: "g1".into() }));
        // Selected corner 0 (10,10 -> px 20,20) -> PlacementHandle
        let h_c0 = hit_test_full(&[], &[], &pls, "F.Cu", Some("g1"), &cam, 200.0, 200.0, 21.0, 19.0);
        assert_eq!(h_c0, Some(Hit::PlacementHandle { id: "g1".into(), corner: 0 }));
        // Resize enforces minimum 2mm span
        let r = resize_bounds([10.0, 10.0, 40.0, 40.0], 2, 55.0, 60.0);
        assert_eq!(r, [10.0, 10.0, 55.0, 60.0]);
        let r_min = resize_bounds([10.0, 10.0, 40.0, 40.0], 2, 10.5, 10.5);
        assert!((r_min[2] - r_min[0]) >= 2.0 && (r_min[3] - r_min[1]) >= 2.0);
        // Parts inside bounds
        let board = json!({"parts": [
            {"r": "U1", "b": [15.0, 15.0, 25.0, 25.0]},
            {"r": "U9", "b": [70.0, 70.0, 80.0, 80.0]},
        ]});
        assert_eq!(parts_in_bounds(&board, [10.0, 10.0, 40.0, 40.0]), vec!["U1".to_string()]);
        assert_eq!(format_net_name("/USB_Output1/PORT_VBUS"), ("PORT_VBUS".into(), "USB_Output1".into()));
        assert_eq!(format_net_name("+3V3_{ISO}"), ("+3V3_ISO".into(), String::new()));
        assert_eq!(format_net_name("/VBAT"), ("VBAT".into(), String::new()));
        assert!(!show_placement_tag(&json!({"name": "U4", "parts": ["U4", "R1"]}), false, false));
        assert!(show_placement_tag(&json!({"name": "U4", "parts": ["U4", "R1"]}), true, false));
        assert!(show_placement_tag(&json!({"name": "SoC Core", "parts": ["U1", "U2"]}), false, false));
        assert!(!show_placement_tag(&json!({"name": "Power", "parts": ["U9"]}), false, false));
    }
}
