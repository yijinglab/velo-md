//! 桌面界面：标题栏 120Hz 遥测 HUD + 可折叠滚动侧栏 + 多行富文本虚拟列表画布 +
//! 2x Retina 公式灯箱 + 状态栏。
//!
//! 视觉规格对齐 `docs/ui-reference.html`（暗黑极客 / 暖白纸感双主题）。
//! 交互核心是块级无缝切换：
//! - 单击任意块 -> 原地变为带 Indigo 描边与左侧 3px 指示条的自适应源码卡片；
//! - 按 `Esc`、点击「完成」或点击画布空白处 -> 局部写回 `Rope` 并即时重排；
//! - 按 `Ctrl/Cmd + Enter` -> 写回当前块并在下方无缝新建并聚焦下一块；
//! - 双击公式或点 `2x` -> 打开 2x Retina BGRA 放大检验灯箱。


#![allow(unused_imports)]

mod canvas;
mod chrome;
mod editing;
mod file_ops;
mod helpers;
mod layout;
mod media;
mod modals;
mod palette;
mod selection;
mod settings_ui;
mod sidebar;
mod smart_edit;
mod table_editor;
mod tabs;
#[cfg(test)]
mod tests;

pub(crate) use helpers::load_window_rgba_icon;
use helpers::*;
use palette::*;
use smart_edit::*;
use table_editor::*;
use tabs::*;

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::num::NonZeroUsize;
use std::ops::Range;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui_kit::base::{v_virtual_list, VirtualListScrollHandle};
use gpui_kit::component::input::{
    Enter, Escape, IndentInline, Input, InputState, MoveDown, MoveLeft, MoveRight, MoveUp, Paste,
    Redo, Textarea, TextareaState, Undo,
};
use gpui_kit::component::theme::{Theme as KitTheme, ThemeMode};
use gpui_kit::component::{Icon, IconName, Sizable};
use gpui_kit::*;
use lru::LruCache;

use crate::document::{Document, HeadingEntry};
use crate::file_io::{self, FolderEntry};
use crate::formatting::{self, BlockFormat, BlockOutcome, InlineFormat};
use crate::image_engine::{self, DecodedImage, ImageMeta, ImageQuality, ImageSource};
use crate::markdown::{self, InlineItem, ListMarker, RichBlock, RichNode, SpanStyle};
use crate::settings::{self, AppSettings, ChinaMirrorId, ImageBedProvider, UpdateChannelMode};
use crate::syntax;
use crate::theme::Theme;
use crate::typst_engine::{self, RenderedFormula};
use crate::updater::{self, DownloadProgress, UpdateCheckOutcome, VerifiedUpdateInfo};
use crate::uploader;

const MENUBAR_HEIGHT: f32 = 38.0;
const TOOLBAR_HEIGHT: f32 = 36.0;
const STATUSBAR_HEIGHT: f32 = 27.0;
const SIDEBAR_WIDTH: f32 = 256.0;
const SIDEBAR_TREE_RENDER_CAP: usize = 1200;
const COLUMN_WIDTH: f32 = 780.0;
const SOURCE_COLUMN_WIDTH: f32 = 820.0;
const MAX_OUTLINE_HEADINGS: usize = 2048;
const MAX_IN_FLIGHT_FORMULAS: usize = 8;
const FORMULA_VIEW_CACHE_CAP: usize = 1024;
/// 后台并发图片解码上限，避免大量图片同时解码抢占 120Hz UI 渲染线程。
const MAX_IN_FLIGHT_IMAGES: usize = 3;
/// 提前预加载当前可视范围之后的 3 张图片，避免一次性全量加载导致卡顿。
const PREFETCH_AHEAD_IMAGES: usize = 3;
/// Lookahead-3 向前扫描的最大块数窗口（纯 SIMD 字节预筛，50 万块文档零卡顿）。
const PREFETCH_SCAN_MAX_BLOCKS: usize = 320;
/// 视图层 GPU `RenderImage` LRU 容量上限（底层另有 128 MiB 字节预算全局缓存）。
const IMAGE_VIEW_CACHE_CAP: usize = 192;
const FRAME_RING_LEN: usize = 240;

/// 编译期预烘焙的 256×256 BGRA 品牌图标原始像素缓冲（零解码开销，切勿再次 R/B 交换）。
const APP_ICON_BGRA_256: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/app_icon_256.bgra"));

/// 顶部一级桌面菜单标识（参考 Typora / VS Code 成熟软件体系）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MenuId {
    File,
    Edit,
    Paragraph,
    Format,
    View,
    Help,
}

/// 三态视图模式（对应顶栏 `[ ✎ 源码 | ◫ 分栏 | 👁 视图 ]` 分段胶囊）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ViewMode {
    /// 纯源码块模式（适合查看原始 Markdown 标记）。
    Source,
    /// 左右分栏对照模式（左源码 / 右实时富文本与 Typst 公式，1:1 块级锁死同步）。
    Split,
    /// 流式实时预览模式（默认 Typora 风格：单击段落无缝切源码卡片）。
    Live,
}

/// 欢迎页入口。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WelcomeAction {
    Open,
    OpenFolder,
    New,
    Showcase,
    Stress,
}

/// 当存在未保存改动时，暂存待用户确认的操作。
#[derive(Debug, Clone, PartialEq, Eq)]
enum PendingAction {
    Open,
    OpenPath(PathBuf),
    Import,
    New,
    GoWelcome,
    CloseTab(usize),
    CloseWindow,
    QuitApp,
}

/// 已上传/封装给 GPUI 的公式位图及其逻辑显示尺寸。
#[derive(Clone)]
struct FormulaEntry {
    image: Arc<RenderImage>,
    logical_w: f32,
    logical_h: f32,
    pixel_w: u32,
    pixel_h: u32,
}

/// 2x Retina 公式放大灯箱状态。
struct FormulaModalState {
    block_ix: usize,
    latex: String,
    scale_factor: f32,
    loading: bool,
    entry: Option<FormulaEntry>,
    error: Option<String>,
    compile_ms: Option<f64>,
    cache_hit: bool,
}

/// 待异步上传到云端图床的本地图片任务。
#[derive(Debug, Clone)]
struct PendingUploadItem {
    local_markdown_url: String,
    local_file_path: PathBuf,
}

/// 设置面板单行文本输入集合（仅在 `settings_open == true` 时同步，日常编辑零开销）。
struct SettingsInputs {
    font_family: Entity<InputState>,
    temp_dir: Entity<InputState>,
    gh_owner: Entity<InputState>,
    gh_repo: Entity<InputState>,
    gh_branch: Entity<InputState>,
    gh_token: Entity<InputState>,
    gh_prefix: Entity<InputState>,
    gh_domain: Entity<InputState>,
    cos_secret_id: Entity<InputState>,
    cos_secret_key: Entity<InputState>,
    cos_bucket: Entity<InputState>,
    cos_region: Entity<InputState>,
    cos_prefix: Entity<InputState>,
    cos_domain: Entity<InputState>,
    cos_url_suffix: Entity<InputState>,
    oss_ak_id: Entity<InputState>,
    oss_ak_secret: Entity<InputState>,
    oss_bucket: Entity<InputState>,
    oss_endpoint: Entity<InputState>,
    oss_prefix: Entity<InputState>,
    oss_domain: Entity<InputState>,
    oss_url_suffix: Entity<InputState>,
    web_api_url: Entity<InputState>,
    web_post_param: Entity<InputState>,
    web_json_path: Entity<InputState>,
    web_headers: Entity<InputState>,
    web_body: Entity<InputState>,
}

/// 已封装给 GPUI 的文档图片纹理（含渐进式质量阶段与原始分辨率）。
#[derive(Clone)]
struct ImageViewEntry {
    image: Arc<RenderImage>,
    orig_w: u32,
    orig_h: u32,
    file_bytes: u64,
    format_label: &'static str,
    quality: ImageQuality,
    decode_ms: f64,
}

/// 高清图片放大灯箱状态。
struct ImageModalState {
    block_ix: usize,
    alt: String,
    raw_src: String,
    loading: bool,
    entry: Option<ImageViewEntry>,
    error: Option<String>,
}

/// 块内细粒度撤销步分类：相邻同词连续敲击可温和合并，换行/删字/粘贴/格式化/自动闭合均严格独立成步。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AtomicEditKind {
    TypingWord,
    WhitespaceOrPunct,
    Newline,
    Delete,
    Discrete,
}

#[derive(Debug, Clone)]
struct DraftStep {
    text: String,
    cursor: usize,
    kind: AtomicEditKind,
    run_chars: usize,
    at: Instant,
}

/// 当前激活编辑块的原子级撤销栈：
/// - 在块内按 `Ctrl/Cmd+Z` / `Ctrl/Cmd+Y` 时每次严格回退/重做单步操作；
/// - 切块或按 `Esc` 提交时将每一步拆分为首尾衔接的 `EditRecord` 压入 `Document::history`，
///   彻底杜绝「一次撤销回滚整个区块内多次操作」的问题。
struct ActiveBlockHistory {
    block_ix: usize,
    steps: Vec<DraftStep>,
    cursor_idx: usize,
    /// 若用户主动编辑了已有闭合代码块的开头 ```` ``` ```` 行，记录其行首偏移以触发语言补全浮层。
    edited_fence_line: Option<usize>,
}

/// ```` ``` ```` 代码块语言自动补全浮层状态（支持前缀筛选、`↑`/`↓` 选择、`Enter`/`Tab`/点击确认、`Esc` 关闭）。
#[derive(Debug, Clone)]
struct FenceCompletionPopup {
    block_ix: usize,
    line_start: usize,
    line_end: usize,
    prefix: String,
    candidates: Vec<syntax::CodeLangOption>,
    selected_idx: usize,
}

/// 滚动条与分栏拖拽目标区域：右侧主画布滚动条、左侧边栏滚动条、或双栏模式中间分栏线。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScrollbarTarget {
    Canvas,
    Sidebar,
    SplitDivider,
}

/// 画布文本选区端点：块下标 + 该块纯文本（预览态）或源码（源码态）内的合法 UTF-8 字节偏移。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CanvasSelectionPoint {
    block_ix: usize,
    offset: usize,
}

/// 画布级文本与跨块选区（在流式视图、分栏模式与源码跨块拖拽中共享）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CanvasSelection {
    anchor: CanvasSelectionPoint,
    focus: CanvasSelectionPoint,
    /// `true` 表示按源码文本坐标系选区（纯源码模式 / 分栏左侧源码栏）；
    /// `false` 表示按流式预览渲染文本坐标系选区（流式视图 / 分栏右侧预览栏）。
    source_pane: bool,
}

impl CanvasSelection {
    fn ordered(&self) -> (CanvasSelectionPoint, CanvasSelectionPoint) {
        if self.anchor.block_ix < self.focus.block_ix
            || (self.anchor.block_ix == self.focus.block_ix
                && self.anchor.offset <= self.focus.offset)
        {
            (self.anchor, self.focus)
        } else {
            (self.focus, self.anchor)
        }
    }

    fn is_empty(&self) -> bool {
        self.anchor == self.focus
    }
}

/// 视口内单行窗格的实时屏幕命中盒（每帧由 0×0 探针更新，零事件拦截）。
#[derive(Clone, Copy)]
struct RowHitBox {
    ix: usize,
    source_pane: bool,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
}

/// 鼠标拖拽文本选区实时状态（由窗口 Capture 级事件驱动，支持单块划词 + 跨块连选 + 边缘滚动）。
#[derive(Clone, Copy)]
struct DragSelectState {
    anchor: CanvasSelectionPoint,
    source_pane: bool,
    start_x: f32,
    start_y: f32,
    last_x: f32,
    last_y: f32,
    /// 是否已超过拖动阈值或越出起始块边界而升级为可见画布选区。
    promoted: bool,
    /// 纯源码模式激活态内的初始拖拽：先放行 Textarea 原生单块划词，一旦指针跨出起始块立即无缝接管为跨块选区。
    deferred_source_multi: bool,
    last_notify: Instant,
    last_autoscroll: Instant,
    trailing_scheduled: bool,
    generation: u64,
}

/// 滚动条拖拽状态（右侧主画布与左侧边栏共用窗口 Capture 级追踪）：
/// - 用归一化抓握比例 `grab_ratio` 消除行高变化时的滑块跳动；
/// - 记录真实指针坐标，彻底过滤 GPUI 重绘合成的 0 位移 `!ev.dragging()` 假事件；
/// - 8ms (125Hz) 帧合并 + 代际尾部对齐定时器，消除 1000Hz 鼠标事件洪泛卡顿。
#[derive(Clone, Copy)]
struct ScrollbarDragState {
    target: ScrollbarTarget,
    grab_ratio: f32,
    last_x: f32,
    last_y: f32,
    last_notify: Instant,
    trailing_scheduled: bool,
    generation: u64,
}

/// 软件更新状态机（供启动静默检测提示条与「关于 Velo-MD」更新中心共享）。
enum UpdateUiState {
    Idle,
    Checking,
    UpToDate {
        channel: String,
        elapsed_ms: u64,
        switched_mirror: bool,
    },
    Available(VerifiedUpdateInfo),
    Downloading {
        info: VerifiedUpdateInfo,
        progress: Arc<DownloadProgress>,
    },
    ReadyToInstall {
        info: VerifiedUpdateInfo,
        saved_path: PathBuf,
        sha256_hex: String,
        channel: String,
        switched_mirror: bool,
        can_self_replace: bool,
        used_delta: bool,
        downloaded_bytes: u64,
    },
    Error {
        message: String,
        is_security_alert: bool,
    },
}

impl UpdateUiState {
    fn available_version(&self) -> Option<&str> {
        match self {
            Self::Available(info)
            | Self::Downloading { info, .. }
            | Self::ReadyToInstall { info, .. } => Some(info.version.as_str()),
            _ => None,
        }
    }
}

pub struct EditorView {
    /// 零延迟预烘焙 256×256 BGRA 品牌图标纹理（欢迎页、顶栏、关于弹窗共享）。
    app_icon: Arc<RenderImage>,
    doc: Document,
    /// 每块的基础预览高度（逻辑像素），与 `doc.blocks` 等长，支持 O(1) 增量更新。
    base_heights: Vec<f32>,
    /// 传给 `v_virtual_list` 的精确行高表；渲染行严格复用该高度，保证 1:1 零错位。
    item_sizes: Rc<Vec<Size<Pixels>>>,
    active_block: Option<usize>,
    /// 预览态键盘选中块（方向键上下移动 + Enter 进入编辑）。
    selected_block: Option<usize>,
    input: Entity<TextareaState>,
    dark: bool,
    /// 侧边栏当前页签：`0 = 文件树`、`1 = 文档大纲`、`2 = 跳行与指标`。
    sidebar_tab: usize,
    sidebar_open: bool,
    zen_mode: bool,
    help_open: bool,
    about_open: bool,
    /// 当前展开的一级下拉菜单（点击空白处或按 Esc 关闭，展开态悬停自动切换）。
    open_menu: Option<MenuId>,
    /// 当前视图模式：源码 / 分栏 / 流式视图。
    view_mode: ViewMode,
    /// 是否展示第二行「常见操作与 Markdown 快捷工具栏」。
    toolbar_open: bool,
    /// 鼠标悬停在工具栏按钮上时的实时操作说明与快捷键提示。
    hovered_hint: Option<&'static str>,
    /// 已打开的工作区根目录及展开状态与扁平文件树。
    workspace_folder: Option<PathBuf>,
    expanded_dirs: HashSet<PathBuf>,
    folder_entries: Vec<FolderEntry>,
    /// 最近打开的文件列表（供「文件(F) -> 最近打开」与文件树侧栏复用）。
    recent_files: Vec<PathBuf>,
    /// 导入外部文件后的建议保存文件名（如 `data.csv` -> `data.md`）。
    suggested_save_name: Option<String>,
    /// 视口级 RichBlock AST 缓存（按 `(block_ix, doc.revision)` 命中，滚屏零重复解析）。
    parsed_cache: LruCache<(usize, usize), Arc<RichBlock>>,
    /// 公式缓存键 -> 已构造好的 `RenderImage` 与逻辑尺寸。
    formulas: HashMap<u64, FormulaEntry>,
    /// 渲染失败的公式 -> 错误信息（防止错误公式每帧重复派发打满 CPU）。
    formula_errors: HashMap<u64, String>,
    /// 正在后台渲染的公式键集合（配合并发上限防滚屏风暴）。
    pending: HashSet<u64>,
    /// 视图层图片纹理 LRU 缓存（按 `(source, width_bucket)` 命中，回滚零闪烁）。
    images: LruCache<u64, ImageViewEntry>,
    /// 零解码头部探测元数据（0-CLS 精确宽高比行高）。
    image_metas: HashMap<u64, ImageMeta>,
    /// 加载失败或离线外链图片的错误信息（防止每帧重复派发）。
    image_errors: HashMap<u64, String>,
    /// 正在后台渐进解码的图片键集合（严格受 `MAX_IN_FLIGHT_IMAGES` 并发上限约束）。
    pending_images: HashSet<u64>,
    /// Lookahead-3 预加载扫描锚点 `(range.end, doc.revision)`，静止帧零重复扫描。
    last_image_prefetch_anchor: Option<(usize, usize)>,
    /// 当前可视范围后续内待预加载的至多 3 张图片 `(block_ix, raw_src, width_hint)`。
    lookahead_image_targets: Vec<(usize, String, Option<f32>)>,
    /// 共享预加载最远块号，供后台线程判定任务是否已大幅滚出视口。
    prefetch_horizon_block: Arc<AtomicUsize>,
    /// 高清图片放大灯箱。
    image_modal: Option<ImageModalState>,
    /// 共享可见块区间 `(start, end)`，后台线程在编译前检查块是否已大幅滚出视口。
    visible_window: Arc<(AtomicUsize, AtomicUsize)>,
    /// 最近一次公式冷渲染与 LRU 命中耗时，供顶栏 HUD 实时展示。
    last_typst_cold_ms: Option<f64>,
    last_typst_warm_ms: Option<f64>,
    /// 最近一次渲染时的窗口缩放因子（默认 1.0）。
    last_scale_factor: f32,
    /// 最近一次主画布预览栏的实际内容宽度（逻辑像素），供异步图片/公式回写行高复用。
    last_preview_content_w: f32,
    /// 最近一次纯源码模式栏的实际排版宽度（逻辑像素），供无框直编与跨块折行定位复用。
    last_source_content_w: f32,
    /// 最近一次双栏模式左侧源码栏的实际外部宽度（逻辑像素），供左右行高同步与拖拽命中复用。
    last_split_left_w: f32,
    /// 双栏模式左右分栏比例（`0.22..=0.78`，默认 `0.50`，双击中间分栏线重置）。
    split_ratio: f32,
    /// 双栏模式中间分栏拖拽柄悬停态。
    split_divider_hovered: bool,
    /// 240 帧环形缓冲区：记录 `EditorView::render` 主线程耗时（微秒），计算实时 p99。
    frame_times_us: [u32; FRAME_RING_LEN],
    frame_cursor: usize,
    frame_samples: usize,
    /// 防重入时间戳：拦截 `Paste` action + `capture_key_down` + 根快捷键冒泡重复触发图片粘贴。
    last_image_paste_at: Option<Instant>,
    /// 防重入时间戳：避免同一物理方向键同时触发 `capture_action` 与 `capture_key_down` 跨跳两块。
    last_cross_block_nav_at: Option<Instant>,
    /// 连续上下跨块游走时记忆的水平目标列宽（逻辑像素），经过短行或空行后保持纵向对齐。
    vertical_goal_x: Option<(f32, Instant)>,
    /// 2x Retina 公式放大灯箱。
    formula_modal: Option<FormulaModalState>,
    /// 最近点击「复制代码」的块编号与时间戳，用于短时展示「✓ 已复制」。
    copied_code_block: Option<(usize, Instant)>,
    /// 最近点击「复制表格」的块编号与时间戳，用于短时展示「✓ 已复制」。
    copied_table_block: Option<(usize, Instant)>,
    /// 画布级单块/跨块文本选区（流式视图 / 分栏模式 / 源码跨块模式共享）。
    canvas_selection: Option<CanvasSelection>,
    /// 窗口 Capture 级鼠标拖拽选区状态。
    drag_select: Option<DragSelectState>,
    /// 零开销主线程标志：仅当正在划词拖拽时才进入 `entity.update`。
    drag_select_flag: Rc<Cell<bool>>,
    /// 拖拽选区代数，用于取消过期帧合并定时器。
    drag_select_gen: u64,
    /// 零开销标志：当前是否处于纯源码激活编辑态，供 Capture 级左键按压探针决定是否武装跨块升级。
    source_active_flag: Rc<Cell<bool>>,
    /// 拖拽选区或 Shift+Click 刚结束后的短时屏蔽窗口，防止尾随 `ClickEvent` 误进编辑态。
    suppress_click_activate_until: Option<Instant>,
    /// 当前可视行的窗格屏幕坐标表（按帧刷新，供指针坐标映射到块下标与字节偏移）。
    visible_row_bounds: Rc<RefCell<Vec<RowHitBox>>>,
    /// 渲染单个预览块时的临时字节选区范围与流式游标（与 `collect_rich_block_plain_text` 逐字节对齐）。
    current_preview_sel: Option<Range<usize>>,
    preview_text_cursor: usize,
    /// 当前激活块的细粒度原子撤销栈（支持块内单步撤销与提交后跨块单步撤销）。
    active_history: Option<ActiveBlockHistory>,
    /// 代码块语言自动补全浮层状态（输入 ```` ``` ```` 或 ```` ```b ```` 时弹出）。
    fence_popup: Option<FenceCompletionPopup>,
    /// 用户按 `Esc` 主动收起补全浮层时的上下文 `(block_ix, line_start, prefix)`，前缀变化后自动恢复。
    dismissed_fence_key: Option<(usize, usize, String)>,
    /// 防重入时间戳：防止单次物理按键同时被 `capture_action` 与 `capture_key_down` 执行两次。
    last_key_intercept_at: Option<Instant>,
    /// 轻量状态提示（保存成功 / 已复制 / 打开失败等），替代不可见的 `eprintln!`。
    toast: Option<(String, bool, Instant)>,
    /// 脏文档保护：存在未保存改动时先提示保存/放弃/取消。
    pending_action: Option<PendingAction>,
    /// 防止并发弹出多个原生文件选择/另存为对话框。
    file_dialog_open: bool,
    /// 用户已明确确认关闭/退出（或正在执行自更新重启）时放行 `on_window_should_close`，避免二次弹窗。
    allow_close_without_prompt: bool,
    /// 上一次同步给操作系统的窗口标题，避免每帧重复调用系统接口。
    last_window_title: String,
    /// 是否停在欢迎页。
    welcome: bool,
    /// 根节点焦点句柄，用于承接全局快捷键与方向键导航。
    focus_handle: FocusHandle,
    /// 虚拟列表滚动句柄，供大纲跳转、压测跳行、搜索定位与右侧滚动条使用。
    scroll_handle: VirtualListScrollHandle,
    /// 左侧边栏滚动句柄，供目录树与大纲滚轮/滚动条联动。
    sidebar_scroll: ScrollHandle,
    /// 右侧主滚动条拖拽状态（窗口 Capture 级追踪，离窗/跨边框永不中断）。
    scrollbar_drag: Option<ScrollbarDragState>,
    /// 主线程零开销拖拽活跃标记，避免未拖拽时进入 `entity.update`，并确保按下同帧零延迟生效。
    scrollbar_dragging_flag: Rc<Cell<bool>>,
    /// 滚动条拖拽代数，用于取消过期尾部对齐定时器。
    scrollbar_drag_gen: u64,
    /// 右侧主滚动条悬停态（高亮加宽滑块）。
    scrollbar_hovered: bool,
    /// 左侧边栏滚动条悬停态（大纲 / 文件树 / 指标共用，悬停加宽高亮）。
    sidebar_scrollbar_hovered: bool,
    /// 标题大纲。
    headings: Vec<HeadingEntry>,
    /// 全文搜索与替换输入框。
    search_input: Entity<TextareaState>,
    replace_input: Entity<TextareaState>,
    search_open: bool,
    replace_open: bool,
    matches: Vec<usize>,
    match_set: HashSet<usize>,
    match_total_hits: usize,
    search_ms: f64,
    match_cursor: usize,
    last_query: String,
    /// 全局持久化设置（字体/字号/字重/行间距/段间距、自定义临时目录、图床配置）。
    settings: AppSettings,
    settings_open: bool,
    settings_tab: u8,
    settings_bed_tab: u8,
    settings_inputs: SettingsInputs,
    settings_test_status: Option<(String, bool)>,
    settings_test_url: Option<String>,
    settings_testing_bed: bool,
    settings_cache_stats: (usize, u64),
    /// 安全自动更新状态机与启动提示条控制。
    update_state: UpdateUiState,
    update_banner_visible: bool,
    update_banner_dismissed: bool,
    update_check_gen: u64,
    /// 多标签页工作区（当前激活文档存放在 `self.doc`，休眠标签页存放在 `TabEntry.doc`）。
    tabs: Vec<TabEntry>,
    active_tab: usize,
    next_tab_id: u64,
    /// 当前激活文档的磁盘指纹（用于后台检测外部修改并保护自动保存不覆盖外部改动）。
    doc_disk_stamp: Option<crate::workspace_search::DiskStamp>,
    external_change_detected: bool,
    /// 防抖自动保存代际与上次观察修订号。
    autosave_gen: u64,
    autosave_last_rev: usize,
    last_autosave_at: Option<Instant>,
    /// 统一命令面板（Ctrl/Cmd+K）与工作区跨文件全文搜索（Ctrl/Cmd+Shift+F）。
    palette_open: bool,
    palette_mode: PaletteMode,
    palette_input: Entity<TextareaState>,
    palette_last_query: String,
    palette_items: Vec<PaletteItem>,
    palette_selected: usize,
    palette_last_key_at: Option<Instant>,
    ws_search_gen: u64,
    ws_search_loading: bool,
    ws_search_result: crate::workspace_search::WorkspaceSearchResult,
    /// 可交互 `<details>` 折叠块展开状态集合 `(block_ix, node_idx)`。
    expanded_details: HashSet<(usize, usize)>,
    /// 可视化表格编辑器弹窗状态与单元格输入框。
    table_editor: Option<TableEditorState>,
    table_cell_input: Entity<TextareaState>,
}


impl EditorView {
    #[inline]
    pub(super) fn lang(&self) -> crate::settings::UiLang {
        self.settings.language
    }

    #[inline]
    pub(super) fn tr(&self, zh: &'static str, en: &'static str) -> &'static str {
        crate::i18n::tr(self.settings.language, zh, en)
    }

    pub(super) fn set_language(
        &mut self,
        lang: crate::settings::UiLang,
        cx: &mut Context<Self>,
    ) {
        if self.settings.language == lang {
            return;
        }
        self.settings.language = lang;
        let _ = self.settings.save();
        if self.palette_open && self.palette_mode == PaletteMode::All {
            let q = self.palette_last_query.clone();
            self.rebuild_palette_items(&q);
        }
        self.show_toast(
            crate::i18n::tr(
                lang,
                "✓ 界面语言已切换为简体中文",
                "✓ Interface language switched to English",
            ),
            false,
        );
        cx.notify();
    }

    pub(super) fn toggle_language(&mut self, cx: &mut Context<Self>) {
        let next = self.settings.language.toggle();
        self.set_language(next, cx);
    }

    // ---------------------------------------------------------------- 状态栏

    pub(super) fn statusbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme();
        let is_dirty = self.has_unsaved_changes(cx);
        let (mode, mode_fg, mode_bg) = match self.active_block {
            Some(ix) => (
                format!("EDITING · #{}", format_commas(ix)),
                t.accent_bar,
                t.accent_soft_bg,
            ),
            None => match self.view_mode {
                ViewMode::Live => ("LIVE · 120Hz".to_owned(), t.emerald, t.emerald_soft_bg),
                ViewMode::Split => ("SPLIT · 120Hz".to_owned(), t.accent_bar, t.accent_soft_bg),
                ViewMode::Source => ("SOURCE · 120Hz".to_owned(), t.amber, t.amber_soft_bg),
            },
        };
        let focus_ix = self.active_block.or(self.selected_block).unwrap_or(0);
        let (line_no, col_no) = if let Some(ax) = self.active_block {
            let state = self.input.read(cx);
            let val = state.value();
            self.doc
                .line_col_at_block_offset(ax, state.cursor(), Some(val.as_ref()))
        } else {
            self.doc.line_col_at_block_offset(focus_ix, 0, None)
        };
        let range = self
            .doc
            .blocks
            .get(focus_ix)
            .copied()
            .map(|b| {
                format!(
                    "Ln {}, Col {} · {}B",
                    format_commas(line_no),
                    format_commas(col_no),
                    format_commas(b.len())
                )
            })
            .unwrap_or_else(|| "Ln 1, Col 1".to_string());

        let toast_el: AnyElement = if let Some((msg, is_err)) = self.active_toast() {
            div()
                .px(px(8.0))
                .py(px(1.0))
                .rounded(px(4.0))
                .bg(rgb(if is_err {
                    t.danger_bg
                } else {
                    t.emerald_soft_bg
                }))
                .text_size(px(10.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(rgb(if is_err { t.danger } else { t.emerald }))
                .child(msg.to_owned())
                .into_any_element()
        } else {
            div().into_any_element()
        };

        div()
            .h(px(STATUSBAR_HEIGHT))
            .w_full()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(10.0))
            .px(px(12.0))
            .bg(rgb(t.bg_frame))
            .child(
                div()
                    .px(px(7.0))
                    .py(px(1.0))
                    .rounded(px(4.0))
                    .bg(rgb(mode_bg))
                    .text_size(px(9.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(mode_fg))
                    .child(mode),
            )
            .child(
                div()
                    .text_size(px(10.5))
                    .text_color(rgb(t.text_muted))
                    .child(range),
            )
            .child(toast_el)
            .child(div().flex_1())
            .child(
                div()
                    .text_size(px(10.5))
                    .text_color(rgb(t.text_muted))
                    .child(format!(
                        "Block #{} / {}",
                        format_commas(focus_ix),
                        format_commas(self.doc.block_count())
                    )),
            )
            .child(div().w(px(1.0)).h(px(11.0)).bg(rgb(t.border_subtle)))
            .child(
                div()
                    .text_size(px(10.5))
                    .text_color(rgb(t.text_muted))
                    .child(format!("LRU {}/1024", typst_engine::cached_count())),
            )
            .child(div().w(px(1.0)).h(px(11.0)).bg(rgb(t.border_subtle)))
            .child(
                div()
                    .text_size(px(10.5))
                    .text_color(rgb(t.text_muted))
                    .child(format!(
                        "{} {}",
                        self.tr("撤销", "Undo"),
                        self.total_undo_depth(cx)
                    )),
            )
            .child(div().w(px(1.0)).h(px(11.0)).bg(rgb(t.border_subtle)))
            .child(
                div()
                    .id("statusbar-lang-toggle")
                    .px(px(6.0))
                    .py(px(1.0))
                    .rounded(px(4.0))
                    .bg(rgb(t.bg_elevated))
                    .border_1()
                    .border_color(rgb(t.border_hairline))
                    .text_size(px(9.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(t.text_secondary))
                    .cursor_pointer()
                    .hover(move |s| s.bg(rgb(t.bg_hover)).text_color(rgb(t.text_primary)))
                    .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                        this.toggle_language(cx);
                    }))
                    .child(self.lang().short_code()),
            )
            .child(div().w(px(1.0)).h(px(11.0)).bg(rgb(t.border_subtle)))
            .child(
                div()
                    .text_size(px(10.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(rgb(if self.external_change_detected {
                        t.amber
                    } else if is_dirty {
                        t.amber
                    } else {
                        t.emerald
                    }))
                    .child(if self.external_change_detected {
                        self.tr("外部已修改", "Modified Externally")
                    } else if is_dirty {
                        if self.settings.auto_save_enabled && self.doc.path().is_some() {
                            self.tr("未保存 · 自动保存中", "Unsaved · Autosaving")
                        } else {
                            self.tr("未保存", "Unsaved")
                        }
                    } else if self
                        .last_autosave_at
                        .is_some_and(|at| at.elapsed() < Duration::from_secs(6))
                    {
                        self.tr("✓ 已自动保存", "✓ Auto-saved")
                    } else if self.settings.auto_save_enabled {
                        self.tr("已保存 · 自动保存开", "Saved · Auto-save ON")
                    } else {
                        self.tr("已保存", "Saved")
                    }),
            )
    }

    /// ```` ``` ```` 代码块语言自动补全浮层：顶层绝对定位、永不被虚拟列表裁剪，支持键盘 `↑`/`↓`/`Enter`/`Tab`/`Esc` 与鼠标点击。
    pub(super) fn fence_completion_overlay(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if self.welcome || self.open_menu.is_some() {
            return None;
        }
        let popup = self.fence_popup.as_ref()?;
        if popup.candidates.is_empty() {
            return None;
        }

        const MAX_VISIBLE: usize = 8;
        let t = self.theme();
        let vp = window.viewport_size();
        let win_w = vp.width.as_f32().max(320.0);
        let win_h = vp.height.as_f32().max(240.0);

        let total = popup.candidates.len();
        let visible_count = total.min(MAX_VISIBLE);
        let popup_w = 276.0_f32;
        let row_h = 28.0_f32;
        let header_h = 26.0_f32;
        let footer_h = if total > MAX_VISIBLE { 20.0 } else { 0.0 };
        let popup_h = header_h + (visible_count as f32) * row_h + footer_h + 12.0;

        let (cursor_bounds, line_h) = {
            let state = self.input.read(cx);
            let val = state.value();
            let len = val.len();
            let c = formatting::clamp_char_boundary(val.as_ref(), state.cursor().min(len));
            let ls = formatting::clamp_char_boundary(val.as_ref(), popup.line_start.min(len));
            let le = formatting::clamp_char_boundary(val.as_ref(), popup.line_end.min(len));
            let b = state
                .range_to_bounds(&(c..c))
                .or_else(|| state.range_to_bounds(&(ls..le.max(ls))));
            let lh = state
                .line_height()
                .map(|p| p.as_f32())
                .unwrap_or(21.0)
                .max(16.0);
            (b, lh)
        };

        let (raw_left, anchor_top, anchor_bottom) = if let Some(b) = cursor_bounds {
            let bx = b.origin.x.as_f32();
            let by = b.origin.y.as_f32();
            let bh = b.size.height.as_f32().max(line_h);
            (bx, by, by + bh + 6.0)
        } else if let Some(row) = self
            .visible_row_bounds
            .try_borrow()
            .ok()
            .and_then(|list| list.iter().copied().find(|r| r.ix == popup.block_ix))
        {
            (row.x + 28.0, row.y + 34.0, row.y + 62.0)
        } else {
            let fx = if self.sidebar_open && !self.zen_mode {
                SIDEBAR_WIDTH + 48.0
            } else {
                48.0
            };
            (
                fx,
                MENUBAR_HEIGHT + TOOLBAR_HEIGHT + 64.0,
                MENUBAR_HEIGHT + TOOLBAR_HEIGHT + 92.0,
            )
        };

        let left = raw_left.clamp(12.0, (win_w - popup_w - 12.0).max(12.0));
        let top = if anchor_bottom + popup_h <= win_h - STATUSBAR_HEIGHT - 8.0 {
            anchor_bottom
        } else if anchor_top - popup_h - 6.0 >= MENUBAR_HEIGHT + 4.0 {
            anchor_top - popup_h - 6.0
        } else {
            (win_h - STATUSBAR_HEIGHT - popup_h - 8.0).max(MENUBAR_HEIGHT + 4.0)
        };

        let sel = popup.selected_idx.min(total.saturating_sub(1));
        let win_start = if total <= MAX_VISIBLE {
            0
        } else {
            sel.saturating_sub(MAX_VISIBLE / 2)
                .min(total.saturating_sub(MAX_VISIBLE))
        };
        let win_end = (win_start + MAX_VISIBLE).min(total);

        let header_title = if popup.prefix.is_empty() {
            "选择代码块语言".to_owned()
        } else {
            format!("语言补全 · ```{}", popup.prefix)
        };

        let mut card = div()
            .id("fence-completion-popup")
            .absolute()
            .left(px(left))
            .top(px(top))
            .w(px(popup_w))
            .p(px(5.0))
            .rounded(px(9.0))
            .border_1()
            .border_color(rgb(t.accent))
            .bg(rgb(t.bg_elevated))
            .flex()
            .flex_col()
            .gap(px(1.0))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|_this, _ev: &MouseDownEvent, _window, cx| {
                    cx.stop_propagation();
                }),
            )
            .on_click(cx.listener(|_this, _ev: &ClickEvent, _window, cx| {
                cx.stop_propagation();
            }))
            .child(
                div()
                    .h(px(header_h))
                    .px(px(7.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(10.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(t.text_secondary))
                            .child(header_title),
                    )
                    .child(
                        div()
                            .text_size(px(9.5))
                            .text_color(rgb(t.text_muted))
                            .child("↑↓ 选择 · Enter 确认"),
                    ),
            )
            .child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)));

        for idx in win_start..win_end {
            let opt = popup.candidates[idx];
            let is_sel = idx == sel;
            let dot_color = if self.dark {
                opt.accent_dark
            } else {
                opt.accent_light
            };
            let id_label = if opt.id.is_empty() { "plain" } else { opt.id };
            let row_bg = if is_sel {
                t.accent_soft_bg
            } else {
                t.bg_elevated
            };
            let id_fg = if is_sel { t.accent_bar } else { t.text_primary };

            card = card.child(
                div()
                    .id(("fence-lang-opt", idx))
                    .w_full()
                    .h(px(row_h))
                    .px(px(8.0))
                    .rounded(px(6.0))
                    .bg(rgb(row_bg))
                    .hover(move |s| {
                        s.bg(rgb(if is_sel {
                            t.accent_soft_bg
                        } else {
                            t.bg_hover
                        }))
                    })
                    .cursor_pointer()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|_this, _ev: &MouseDownEvent, _window, cx| {
                            cx.stop_propagation();
                        }),
                    )
                    .on_click(cx.listener(move |this, _ev: &ClickEvent, window, cx| {
                        cx.stop_propagation();
                        this.confirm_fence_candidate(idx, window, cx);
                    }))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(7.0))
                            .min_w_0()
                            .child(
                                div()
                                    .w(px(7.0))
                                    .h(px(7.0))
                                    .rounded(px(4.0))
                                    .flex_shrink_0()
                                    .bg(rgb(dot_color)),
                            )
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .font_weight(if is_sel {
                                        FontWeight::SEMIBOLD
                                    } else {
                                        FontWeight::MEDIUM
                                    })
                                    .text_color(rgb(id_fg))
                                    .child(id_label),
                            )
                            .child(
                                div()
                                    .text_size(px(10.5))
                                    .text_color(rgb(t.text_muted))
                                    .child(opt.label),
                            ),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_size(px(9.5))
                            .text_color(rgb(if is_sel { t.accent_bar } else { t.text_muted }))
                            .child(opt.category),
                    ),
            );
        }

        if total > MAX_VISIBLE {
            card = card
                .child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)))
                .child(
                    div()
                        .h(px(footer_h))
                        .px(px(7.0))
                        .flex()
                        .items_center()
                        .justify_between()
                        .text_size(px(9.5))
                        .text_color(rgb(t.text_muted))
                        .child(format!("第 {}/{} 项", sel + 1, total))
                        .child("继续输入筛选 · Esc 关闭"),
                );
        }

        Some(card.into_any_element())
    }
}

impl Render for EditorView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let render_t0 = Instant::now();
        self.sync_active_draft_history(cx);
        self.sync_fence_completion_popup(cx);
        self.sync_active_tab_meta(cx);
        self.tick_autosave_if_needed(cx);
        self.sync_palette_input_in_render(window, cx);
        self.sync_table_cell_input_in_render(window, cx);
        self.sync_window_title(window, cx);
        self.source_active_flag
            .set(self.view_mode == ViewMode::Source && self.active_block.is_some());

        let t = self.theme();
        let show_sidebar = self.sidebar_open && !self.zen_mode;

        // 仅在设置弹窗打开时同步单行设置输入框至 AppSettings（日常编辑零开销）。
        if self.settings_open {
            self.sync_settings_inputs_in_render(window, cx);
        }

        // 搜索框单行化：清洗 Textarea 因按 Enter 插入的换行符并自动跳转下一处命中。
        if self.search_open {
            let raw_query = self.search_input.read(cx).value().to_string();
            if raw_query.contains('\n') || raw_query.contains('\r') {
                let cleaned = raw_query.replace(['\n', '\r'], "");
                self.search_input
                    .update(cx, |s, cx| s.set_value(cleaned.clone(), &mut *window, cx));
                if cleaned != self.last_query {
                    self.run_search(&cleaned);
                } else if !self.matches.is_empty() {
                    let len = self.matches.len();
                    self.match_cursor = (self.match_cursor + 1) % len;
                    let block = self.matches[self.match_cursor];
                    self.selected_block = Some(block);
                    self.scroll_handle
                        .scroll_to_item(block, ScrollStrategy::Center);
                }
            } else if raw_query != self.last_query {
                self.run_search(&raw_query);
            }
            if self.replace_open {
                let raw_rep = self.replace_input.read(cx).value().to_string();
                if raw_rep.contains('\n') || raw_rep.contains('\r') {
                    let cleaned = raw_rep.replace(['\n', '\r'], "");
                    self.replace_input
                        .update(cx, |s, cx| s.set_value(cleaned, &mut *window, cx));
                }
            }
        }

        // 激活态编辑区实时按当前输入行数自适应撑高，并在含公式时后台预编译实时公式预览条。
        if let Some(ix) = self.active_block {
            if ix < self.doc.block_count() {
                let live_val = self.input.read(cx).value().to_string();
                let live_latex = first_latex_in_text(&live_val);
                if let Some(latex) = live_latex.as_ref() {
                    self.ensure_formula(
                        ix,
                        latex.clone(),
                        true,
                        self.last_scale_factor,
                        self.dark,
                        false,
                        cx,
                    );
                }
                let cur_h = self
                    .item_sizes
                    .get(ix)
                    .map(|s| s.height.as_f32())
                    .unwrap_or(0.0);
                let (desired_h, threshold) = if self.view_mode == ViewMode::Source {
                    let (_, row_h) = self.source_editor_and_row_height(
                        ix,
                        live_val.as_ref(),
                        self.last_source_content_w,
                    );
                    (row_h, 0.5)
                } else {
                    let live_lines = live_val.split('\n').count().max(1);
                    let base_h = self.base_heights.get(ix).copied().unwrap_or(38.0);
                    let disp_h = self.display_height_for(ix, base_h);
                    let math_extra = live_latex
                        .as_ref()
                        .map(|latex| {
                            let key = typst_engine::formula_key(
                                latex,
                                true,
                                self.last_scale_factor,
                                self.dark,
                            );
                            self.formulas
                                .get(&key)
                                .map(|e| (e.logical_h + 30.0).clamp(46.0, 184.0))
                                .unwrap_or(46.0)
                        })
                        .unwrap_or(0.0);
                    let card_h = ((live_lines as f32) * 21.0 + 96.0 + math_extra)
                        .clamp(128.0, 680.0)
                        .max(disp_h.min(680.0));
                    (card_h, 2.0)
                };
                if (desired_h - cur_h).abs() > threshold {
                    self.set_item_height(ix, desired_h);
                }
            }
        }

        let root = div()
            .id("editor-root")
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(t.bg_canvas))
            .track_focus(&self.focus_handle)
            .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| {
                this.handle_dropped_paths(paths, window, cx);
            }))
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                this.handle_shortcut(ev, window, cx);
            }));

        if self.welcome {
            let mut view = root.child(self.welcome_view(cx));
            if let Some(menu) = self.open_menu {
                view = view.child(self.menu_dropdown_overlay(menu, cx));
            }
            if self.palette_open {
                view = view.child(self.palette_modal_overlay(cx));
            } else if self.settings_open {
                view = view.child(self.settings_modal_overlay(cx));
            } else if self.help_open {
                view = view.child(self.help_modal_overlay(cx));
            } else if self.about_open {
                view = view.child(self.about_modal_overlay(cx));
            }
            self.record_frame_us(render_t0.elapsed().as_micros() as u32);
            return view;
        }

        let main = if show_sidebar {
            div()
                .flex_1()
                .min_h_0()
                .flex()
                .flex_row()
                .overflow_hidden()
                .child(self.sidebar(window, cx))
                .child(div().w(px(1.0)).h_full().bg(rgb(t.border_hairline)))
                .child(self.canvas(window, cx))
        } else {
            div()
                .flex_1()
                .min_h_0()
                .flex()
                .flex_row()
                .overflow_hidden()
                .child(self.canvas(window, cx))
        };

        let mut tree = root
            .child(self.menubar_header(cx))
            .child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)));

        if self.toolbar_open && !self.zen_mode {
            tree = tree
                .child(self.quick_toolbar(cx))
                .child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)));
        }

        if !self.zen_mode && !self.tabs.is_empty() {
            tree = tree
                .child(self.tab_bar(cx))
                .child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)));
        }

        if let Some(ext_banner) = self.external_change_banner(cx) {
            tree = tree
                .child(ext_banner)
                .child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)));
        }

        if let Some(banner) = self.update_prompt_banner(cx) {
            tree = tree
                .child(banner)
                .child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)));
        }

        if self.search_open {
            tree = tree
                .child(self.search_bar(cx))
                .child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)));
        }

        tree = tree
            .child(main)
            .child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)))
            .child(self.statusbar(cx));

        if let Some(menu) = self.open_menu {
            tree = tree.child(self.menu_dropdown_overlay(menu, cx));
        }

        if self.palette_open {
            tree = tree.child(self.palette_modal_overlay(cx));
        } else if let Some(tbl_modal) = self.table_editor_modal_overlay(cx) {
            tree = tree.child(tbl_modal);
        } else if self.settings_open {
            tree = tree.child(self.settings_modal_overlay(cx));
        } else if let Some(modal) = self.formula_modal.as_ref() {
            tree = tree.child(self.formula_modal_overlay(modal, cx));
        } else if let Some(modal) = self.image_modal.as_ref() {
            tree = tree.child(self.image_modal_overlay(modal, cx));
        } else if self.help_open {
            tree = tree.child(self.help_modal_overlay(cx));
        } else if self.about_open {
            tree = tree.child(self.about_modal_overlay(cx));
        }

        if let Some(popup) = self.fence_completion_overlay(window, cx) {
            tree = tree.child(popup);
        }

        // 未保存修改确认弹窗永远置于最高层级，即使正在打开设置/关于弹窗也能立即提醒。
        if let Some(action) = self.pending_action.clone() {
            tree = tree.child(self.dirty_confirm_modal_overlay(action, cx));
        }

        if !self.welcome {
            tree = tree.child(self.scrollbar_drag_capture(cx));
        }

        self.record_frame_us(render_t0.elapsed().as_micros() as u32);
        tree
    }
}

