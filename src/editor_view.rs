//! 桌面界面：标题栏 120Hz 遥测 HUD + 可折叠滚动侧栏 + 多行富文本虚拟列表画布 +
//! 2x Retina 公式灯箱 + 状态栏。
//!
//! 视觉规格对齐 `docs/ui-reference.html`（暗黑极客 / 暖白纸感双主题）。
//! 交互核心是块级无缝切换：
//! - 单击任意块 -> 原地变为带 Indigo 描边与左侧 3px 指示条的自适应源码卡片；
//! - 按 `Esc`、点击「完成」或点击画布空白处 -> 局部写回 `Rope` 并即时重排；
//! - 按 `Ctrl/Cmd + Enter` -> 写回当前块并在下方无缝新建并聚焦下一块；
//! - 双击公式或点 `2x` -> 打开 2x Retina BGRA 放大检验灯箱。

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
}

impl EditorView {
    pub fn new(doc: Option<Document>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let welcome = doc.is_none();
        let doc = doc.unwrap_or_else(|| Document::from_bytes(b"\n\n"));
        updater::cleanup_stale_self_update_backup();
        let app_settings = AppSettings::load();
        let initial_dark = app_settings.dark_mode;
        KitTheme::change(
            if initial_dark {
                ThemeMode::Dark
            } else {
                ThemeMode::Light
            },
            None,
            cx,
        );
        let input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder("输入 Markdown 正文、代码块或 $LaTeX$ 公式（Esc 完成，Ctrl+Enter 新建下一段）")
        });
        let search_input = cx.new(|cx| {
            TextareaState::new(window, cx).placeholder("全文搜索（支持忽略大小写，Enter 下一处 / Esc 关闭）")
        });
        let replace_input = cx.new(|cx| {
            TextareaState::new(window, cx).placeholder("替换为…")
        });
        let settings_inputs = build_settings_inputs(&app_settings, window, cx);
        let initial_bed_tab = match app_settings.image_bed_provider {
            ImageBedProvider::TencentCos => 1,
            ImageBedProvider::AliyunOss => 2,
            ImageBedProvider::CustomWeb => 3,
            _ => 0,
        };
        let focus_handle = cx.focus_handle();
        let ast_cap = NonZeroUsize::new(128).unwrap_or(NonZeroUsize::MIN);
        let img_cap = NonZeroUsize::new(IMAGE_VIEW_CACHE_CAP).unwrap_or(NonZeroUsize::MIN);
        let mut recent_files = file_io::load_recent_files();
        if let Some(p) = doc.path() {
            file_io::push_recent_file(&mut recent_files, p);
        }

        let mut view = Self {
            app_icon: load_app_icon(),
            doc,
            base_heights: Vec::new(),
            item_sizes: Rc::new(Vec::new()),
            active_block: None,
            selected_block: None,
            input,
            dark: initial_dark,
            sidebar_tab: 1,
            sidebar_open: true,
            zen_mode: false,
            help_open: false,
            about_open: false,
            open_menu: None,
            view_mode: ViewMode::Live,
            toolbar_open: true,
            hovered_hint: None,
            workspace_folder: None,
            expanded_dirs: HashSet::new(),
            folder_entries: Vec::new(),
            recent_files,
            suggested_save_name: None,
            parsed_cache: LruCache::new(ast_cap),
            formulas: HashMap::new(),
            formula_errors: HashMap::new(),
            pending: HashSet::new(),
            images: LruCache::new(img_cap),
            image_metas: HashMap::new(),
            image_errors: HashMap::new(),
            pending_images: HashSet::new(),
            last_image_prefetch_anchor: None,
            lookahead_image_targets: Vec::new(),
            prefetch_horizon_block: Arc::new(AtomicUsize::new(40)),
            image_modal: None,
            visible_window: Arc::new((AtomicUsize::new(0), AtomicUsize::new(40))),
            last_typst_cold_ms: None,
            last_typst_warm_ms: None,
            last_scale_factor: window.scale_factor().clamp(1.0, 4.0),
            last_preview_content_w: COLUMN_WIDTH - 26.0,
            last_source_content_w: SOURCE_COLUMN_WIDTH - 24.0,
            last_split_left_w: 360.0,
            split_ratio: 0.50,
            split_divider_hovered: false,
            frame_times_us: [0u32; FRAME_RING_LEN],
            frame_cursor: 0,
            frame_samples: 0,
            last_image_paste_at: None,
            last_cross_block_nav_at: None,
            vertical_goal_x: None,
            formula_modal: None,
            copied_code_block: None,
            copied_table_block: None,
            canvas_selection: None,
            drag_select: None,
            drag_select_flag: Rc::new(Cell::new(false)),
            drag_select_gen: 0,
            source_active_flag: Rc::new(Cell::new(false)),
            suppress_click_activate_until: None,
            visible_row_bounds: Rc::new(RefCell::new(Vec::with_capacity(64))),
            current_preview_sel: None,
            preview_text_cursor: 0,
            active_history: None,
            fence_popup: None,
            dismissed_fence_key: None,
            last_key_intercept_at: None,
            toast: None,
            pending_action: None,
            allow_close_without_prompt: false,
            last_window_title: String::new(),
            welcome,
            focus_handle,
            scroll_handle: VirtualListScrollHandle::new(),
            sidebar_scroll: ScrollHandle::new(),
            scrollbar_drag: None,
            scrollbar_dragging_flag: Rc::new(Cell::new(false)),
            scrollbar_drag_gen: 0,
            scrollbar_hovered: false,
            sidebar_scrollbar_hovered: false,
            headings: Vec::new(),
            search_input,
            replace_input,
            search_open: false,
            replace_open: false,
            matches: Vec::new(),
            match_set: HashSet::new(),
            match_total_hits: 0,
            search_ms: 0.0,
            match_cursor: 0,
            last_query: String::new(),
            settings: app_settings,
            settings_open: false,
            settings_tab: 0,
            settings_bed_tab: initial_bed_tab,
            settings_inputs,
            settings_test_status: None,
            settings_test_url: None,
            settings_testing_bed: false,
            settings_cache_stats: (0, 0),
            update_state: UpdateUiState::Idle,
            update_banner_visible: false,
            update_banner_dismissed: false,
            update_check_gen: 0,
        };
        view.refresh_headings();
        view.rebuild_all_heights();
        view.focus_handle.focus(window, cx);
        if view.settings.auto_check_updates {
            view.trigger_update_check(false, cx);
        }
        view
    }

    /// 刷新左侧大纲缓存。
    fn refresh_headings(&mut self) {
        self.headings = self.doc.headings(MAX_OUTLINE_HEADINGS);
    }

    /// 在块写回/插入/删除后更新大纲：常规文档（<= 1 万块）全量重扫以杜绝索引漂移；
    /// 50MB 级超大文档在未涉及标题标记时走 O(H) 增量平移。
    fn refresh_headings_after_edit(
        &mut self,
        ix: usize,
        old_count: usize,
        new_count: usize,
        maybe_changed: bool,
    ) {
        if self.doc.block_count() <= 10_000 || maybe_changed {
            self.refresh_headings();
            return;
        }
        let delta = new_count as isize - old_count as isize;
        if delta == 0 {
            return;
        }
        if new_count == 0 && old_count > 0 {
            self.headings.retain(|h| h.block < ix || h.block >= ix + old_count);
        }
        for h in &mut self.headings {
            if h.block >= ix + old_count {
                h.block = h.block.saturating_add_signed(delta);
            }
        }
    }

    // ------------------------------------------------------------ 状态反馈与遥测

    fn show_toast(&mut self, msg: impl Into<String>, is_error: bool) {
        self.toast = Some((msg.into(), is_error, Instant::now()));
    }

    fn active_toast(&self) -> Option<(&str, bool)> {
        let (msg, is_error, at) = self.toast.as_ref()?;
        if at.elapsed() < Duration::from_secs(4) {
            Some((msg.as_str(), *is_error))
        } else {
            None
        }
    }

    fn record_frame_us(&mut self, us: u32) {
        self.frame_times_us[self.frame_cursor] = us;
        self.frame_cursor = (self.frame_cursor + 1) % FRAME_RING_LEN;
        if self.frame_samples < FRAME_RING_LEN {
            self.frame_samples += 1;
        }
    }

    fn frame_p99_ms(&self) -> f64 {
        let n = self.frame_samples;
        if n == 0 {
            return 0.0;
        }
        let mut buf = [0u32; FRAME_RING_LEN];
        buf[..n].copy_from_slice(&self.frame_times_us[..n]);
        let slice = &mut buf[..n];
        slice.sort_unstable();
        let idx = ((n - 1) * 99) / 100;
        slice[idx] as f64 / 1000.0
    }

    /// 检测当前窗口是否存在未保存修改（涵盖已写入文档的脏修订与当前激活块内尚未按 Esc 提交的实时草稿）。
    fn has_unsaved_changes(&self, cx: &App) -> bool {
        if self.welcome {
            return false;
        }
        if self.doc.is_dirty() {
            return true;
        }
        if let Some(ix) = self.active_block {
            if ix < self.doc.block_count() {
                let live = self.input.read(cx).value();
                let saved_body = self.doc.edit_text(ix);
                if live.as_ref() != saved_body {
                    return true;
                }
            }
        }
        false
    }

    /// 操作系统窗口关闭拦截（点击标题栏 `×`、`Alt+F4`、macOS 红点等）：
    /// - 无未保存改动（或已确认关闭）时返回 `true` 允许直接关闭；
    /// - 存在未保存改动（含激活块内尚未提交草稿）时提交草稿、弹出居中确认框并返回 `false` 阻止关闭。
    pub fn handle_window_should_close(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.allow_close_without_prompt {
            return true;
        }
        if !self.has_unsaved_changes(cx) {
            return true;
        }
        self.open_menu = None;
        self.commit_active_block(Some(window), cx);
        self.pending_action = Some(PendingAction::CloseWindow);
        self.focus_handle.focus(window, cx);
        cx.notify();
        false
    }

    fn sync_window_title(&mut self, window: &mut Window, cx: &App) {
        let desired = if self.welcome {
            "Velo-MD — High-Throughput Markdown & Typst Studio".to_owned()
        } else {
            let name = self
                .doc
                .path()
                .and_then(|p| p.file_name())
                .and_then(|s| s.to_str())
                .unwrap_or("未命名文稿.md");
            if self.has_unsaved_changes(cx) {
                format!("● {name} — Velo-MD")
            } else {
                format!("{name} — Velo-MD")
            }
        };
        if self.last_window_title != desired {
            window.set_window_title(&desired);
            self.last_window_title = desired;
        }
    }

    // ------------------------------------------------------------ 文件操作、工作区与导入导出

    fn close_menu(&mut self, cx: &mut Context<Self>) {
        if self.open_menu.is_some() {
            self.open_menu = None;
            cx.notify();
        }
    }

    /// 需要替换当前文档或关闭窗口/退出应用的操作统一走脏检查：未修改直接执行，已修改弹出居中确认弹窗。
    fn request_action(&mut self, action: PendingAction, window: &mut Window, cx: &mut Context<Self>) {
        self.open_menu = None;
        self.commit_active_block(Some(window), cx);
        if !self.welcome && self.doc.is_dirty() {
            self.pending_action = Some(action);
            self.focus_handle.focus(window, cx);
            cx.notify();
            return;
        }
        self.execute_action(action, window, cx);
    }

    fn execute_action(&mut self, action: PendingAction, window: &mut Window, cx: &mut Context<Self>) {
        self.pending_action = None;
        match action {
            PendingAction::Open => self.open_dialog_now(window, cx),
            PendingAction::OpenPath(path) => self.open_path_now(path, window, cx),
            PendingAction::Import => self.import_dialog_now(window, cx),
            PendingAction::New => self.new_document_now(window, cx),
            PendingAction::GoWelcome => {
                self.welcome = true;
                self.active_block = None;
                self.formula_modal = None;
                self.image_modal = None;
                self.help_open = false;
                self.about_open = false;
                self.search_open = false;
                self.replace_open = false;
                self.open_menu = None;
                self.clear_scrollbar_drag();
                self.clear_canvas_selection();
                cx.notify();
            }
            PendingAction::CloseWindow => {
                self.allow_close_without_prompt = true;
                if cx.windows().len() <= 1 {
                    cx.quit();
                } else {
                    window.remove_window();
                }
            }
            PendingAction::QuitApp => {
                self.allow_close_without_prompt = true;
                cx.quit();
            }
        }
    }

    fn open_dialog_now(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let picked = rfd::FileDialog::new()
            .set_title("打开 Markdown 文稿")
            .add_filter("Markdown & 文本", &["md", "markdown", "mdown", "mkd", "txt"])
            .pick_file();
        let Some(path) = picked else {
            return;
        };
        self.open_path_now(path, window, cx);
    }

    fn open_path_now(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        if file_io::is_native_markdown_file(&path) {
            match Document::open(&path) {
                Ok(doc) => {
                    let name = path
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("文档")
                        .to_owned();
                    let ms = doc.stats.total_ms;
                    let blocks = doc.block_count();
                    file_io::push_recent_file_in_memory(&mut self.recent_files, &path);
                    let recent_snapshot = self.recent_files.clone();
                    cx.background_executor()
                        .spawn(async move {
                            file_io::persist_recent_files(&recent_snapshot);
                        })
                        .detach();
                    self.suggested_save_name = None;
                    self.replace_document(doc, window, cx);
                    self.show_toast(
                        format!("已打开 {name}（{} 块 · {:.1}ms）", format_commas(blocks), ms),
                        false,
                    );
                }
                Err(err) => {
                    self.show_toast(format!("打开失败: {err}"), true);
                    cx.notify();
                }
            }
        } else {
            self.import_path_now(path, window, cx);
        }
    }

    /// 打开本地文件夹并在左侧「文件」页签展示目录树。
    fn open_folder_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_menu = None;
        let picked = rfd::FileDialog::new()
            .set_title("打开工作区文件夹")
            .pick_folder();
        let Some(dir) = picked else {
            return;
        };
        self.set_workspace_folder(dir, window, cx);
    }

    fn set_workspace_folder(&mut self, dir: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let folder_name = dir
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("工作区")
            .to_owned();
        self.expanded_dirs.clear();
        self.folder_entries = file_io::scan_workspace_folder(&dir, &self.expanded_dirs, 2000);
        self.workspace_folder = Some(dir);
        self.sidebar_open = true;
        self.sidebar_tab = 0;
        self.sidebar_scroll.set_offset(Point::new(px(0.0), px(0.0)));
        self.zen_mode = false;

        // 若停留在欢迎页，优先自动打开根目录首篇 Markdown，否则进入空白画布以便立刻浏览左侧文件树。
        if self.welcome {
            let first_md = self
                .folder_entries
                .iter()
                .find(|e| !e.is_dir && file_io::is_native_markdown_file(&e.path))
                .map(|e| e.path.clone());
            if let Some(md_path) = first_md {
                self.open_path_now(md_path, window, cx);
            } else {
                self.replace_document(Document::from_bytes(b"\n\n"), window, cx);
            }
        }
        self.show_toast(
            format!(
                "已打开文件夹 {folder_name}（{} 项）",
                format_commas(self.folder_entries.len())
            ),
            false,
        );
        self.schedule_sidebar_layout_sync(cx);
        cx.notify();
    }

    fn refresh_folder_tree(&mut self, cx: &mut Context<Self>) {
        if let Some(root) = self.workspace_folder.clone() {
            self.folder_entries = file_io::scan_workspace_folder(&root, &self.expanded_dirs, 2000);
            self.schedule_sidebar_layout_sync(cx);
            cx.notify();
        }
    }

    fn toggle_folder_dir(&mut self, dir: PathBuf, cx: &mut Context<Self>) {
        if !self.expanded_dirs.remove(&dir) {
            self.expanded_dirs.insert(dir);
        }
        self.refresh_folder_tree(cx);
    }

    /// 新建独立桌面窗口。
    fn new_window(&mut self, cx: &mut Context<Self>) {
        self.open_menu = None;
        crate::spawn_editor_window(None, cx);
        self.show_toast("✓ 已打开新的 Velo-MD 窗口", false);
        cx.notify();
    }

    /// 导入外部文件（HTML / CSV / TSV / LaTeX / 源码 / 纯文本）为未保存的 Markdown 文稿。
    fn import_dialog_now(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let picked = rfd::FileDialog::new()
            .set_title("导入文件为 Markdown")
            .add_filter(
                "支持导入格式 (HTML / CSV / TSV / LaTeX / 代码 / TXT)",
                &[
                    "html", "htm", "csv", "tsv", "tex", "txt", "rs", "py", "js", "ts", "json",
                    "toml", "yaml", "yml", "c", "cpp", "go", "java", "sql", "sh",
                ],
            )
            .pick_file();
        let Some(path) = picked else {
            return;
        };
        self.import_path_now(path, window, cx);
    }

    fn import_path_now(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        match file_io::import_to_markdown(&path) {
            Ok((md, suggested)) => {
                let mut doc = Document::from_bytes(md.as_bytes());
                // 标记为未保存新文稿，确保按 Ctrl+S 走另存为 .md 而不会误覆写原导入文件。
                doc.revision = 1;
                doc.saved_revision = 0;
                self.suggested_save_name = Some(suggested.clone());
                self.replace_document(doc, window, cx);
                self.show_toast(
                    format!("✓ 已导入并转换为 Markdown（建议另存为 {suggested}）"),
                    false,
                );
            }
            Err(err) => {
                self.show_toast(format!("导入失败: {err}"), true);
                cx.notify();
            }
        }
    }

    fn export_stem(&self) -> String {
        if let Some(stem) = self
            .doc
            .path()
            .and_then(|p| p.file_stem())
            .and_then(|s| s.to_str())
        {
            return stem.to_owned();
        }
        if let Some(name) = &self.suggested_save_name {
            return name.trim_end_matches(".md").to_owned();
        }
        "velo-md-document".to_owned()
    }

    fn export_html_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_menu = None;
        if self.welcome {
            return;
        }
        self.commit_active_block(Some(window), cx);
        let stem = self.export_stem();
        let picked = rfd::FileDialog::new()
            .set_title("导出为自包含 HTML（含离线 Typst 公式）")
            .add_filter("HTML 网页", &["html", "htm"])
            .set_file_name(format!("{stem}.html"))
            .save_file();
        let Some(out_path) = picked else {
            return;
        };
        match file_io::export_html(&self.doc, &out_path, &stem, false) {
            Ok(()) => {
                let name = out_path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("export.html");
                self.show_toast(format!("✓ 已导出 HTML 至 {name}"), false);
            }
            Err(err) => self.show_toast(format!("导出 HTML 失败: {err}"), true),
        }
        cx.notify();
    }

    fn export_typst_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_menu = None;
        if self.welcome {
            return;
        }
        self.commit_active_block(Some(window), cx);
        let stem = self.export_stem();
        let picked = rfd::FileDialog::new()
            .set_title("导出为 Typst 源码")
            .add_filter("Typst 源码", &["typ"])
            .set_file_name(format!("{stem}.typ"))
            .save_file();
        let Some(out_path) = picked else {
            return;
        };
        match file_io::export_typst(&self.doc, &out_path) {
            Ok(()) => {
                let name = out_path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("export.typ");
                self.show_toast(format!("✓ 已导出 Typst 源码至 {name}"), false);
            }
            Err(err) => self.show_toast(format!("导出 Typst 失败: {err}"), true),
        }
        cx.notify();
    }

    fn export_txt_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_menu = None;
        if self.welcome {
            return;
        }
        self.commit_active_block(Some(window), cx);
        let stem = self.export_stem();
        let picked = rfd::FileDialog::new()
            .set_title("导出为纯文本")
            .add_filter("纯文本", &["txt"])
            .set_file_name(format!("{stem}.txt"))
            .save_file();
        let Some(out_path) = picked else {
            return;
        };
        match file_io::export_plain_text(&self.doc, &out_path) {
            Ok(()) => {
                let name = out_path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("export.txt");
                self.show_toast(format!("✓ 已导出纯文本至 {name}"), false);
            }
            Err(err) => self.show_toast(format!("导出纯文本失败: {err}"), true),
        }
        cx.notify();
    }

    /// 生成带 A4 `@media print` 样式与离线 4x Typst 公式的打印预览页并调起系统打印 / 另存为 PDF。
    fn print_document(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_menu = None;
        if self.welcome {
            return;
        }
        self.commit_active_block(Some(window), cx);
        let title = self.export_stem();
        let preview_path = settings::effective_temp_dir().join("velo-md-print-preview.html");
        match file_io::export_html(&self.doc, &preview_path, &title, true) {
            Ok(()) => match file_io::launch_in_system_browser(&preview_path) {
                Ok(()) => self.show_toast("✓ 已生成印刷级打印预览并调起系统打印（支持另存为 PDF）", false),
                Err(err) => self.show_toast(format!("打印预览已生成，但无法自动打开浏览器: {err}"), true),
            },
            Err(err) => self.show_toast(format!("生成打印预览失败: {err}"), true),
        }
        cx.notify();
    }

    /// 选择本地图片并插入 Markdown 图片语法（优先相对路径）。
    fn insert_image_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_menu = None;
        if self.welcome {
            return;
        }
        let picked = rfd::FileDialog::new()
            .set_title("选择要插入的图片")
            .add_filter(
                "图片文件",
                &["png", "jpg", "jpeg", "gif", "webp", "svg", "bmp", "ico", "tif", "tiff"],
            )
            .pick_file();
        let Some(img_path) = picked else {
            return;
        };
        let (alt, url) = file_io::format_local_image_markdown_link(
            &img_path,
            self.doc.path(),
            self.workspace_folder.as_deref(),
        );
        let uploads = vec![PendingUploadItem {
            local_markdown_url: url.clone(),
            local_file_path: img_path,
        }];
        self.insert_pasted_images(vec![(alt, url)], None, uploads, window, cx);
    }

    /// 从剪贴板项提取所有可粘贴的图片（优先级：位图数据 -> 复制的本地图片文件 -> Data URI -> 可选单行图片路径）。
    fn collect_pasted_images_from_item(
        &self,
        item: &ClipboardItem,
        allow_plain_path: bool,
    ) -> Result<(Vec<(String, String)>, Option<String>, Vec<PendingUploadItem>), String> {
        let doc_path = self.doc.path();
        let ws_dir = self.workspace_folder.as_deref();
        let mut images: Vec<(String, String)> = Vec::new();
        let mut uploads: Vec<PendingUploadItem> = Vec::new();
        let mut saved_dir_hint: Option<String> = None;

        // 1) 系统截图 / 浏览器「复制图像」写入的原始位图（ClipboardEntry::Image）
        for entry in item.entries() {
            if let ClipboardEntry::Image(img) = entry {
                let bytes = img.bytes();
                if bytes.is_empty() {
                    continue;
                }
                let (raw_ext, transcode_to_png) = match img.format() {
                    gpui_kit::ImageFormat::Png => ("png", false),
                    gpui_kit::ImageFormat::Jpeg => ("jpg", false),
                    gpui_kit::ImageFormat::Webp => ("webp", false),
                    gpui_kit::ImageFormat::Gif => ("gif", false),
                    gpui_kit::ImageFormat::Svg => ("svg", false),
                    gpui_kit::ImageFormat::Bmp => ("bmp", true),
                    _ => ("png", true),
                };
                let saved = file_io::save_pasted_image(
                    bytes,
                    raw_ext,
                    transcode_to_png,
                    doc_path,
                    ws_dir,
                )
                .map_err(|err| format!("保存剪贴板图片失败: {err}"))?;
                if saved_dir_hint.is_none() {
                    saved_dir_hint = saved
                        .saved_path
                        .parent()
                        .and_then(|p| p.file_name())
                        .and_then(|s| s.to_str())
                        .map(str::to_owned);
                }
                uploads.push(PendingUploadItem {
                    local_markdown_url: saved.markdown_url.clone(),
                    local_file_path: saved.saved_path,
                });
                images.push((saved.alt, saved.markdown_url));
            }
        }
        if !images.is_empty() {
            return Ok((images, saved_dir_hint, uploads));
        }

        // 2) 资源管理器 / Finder 复制的本地图片文件（ClipboardEntry::ExternalPaths）
        for entry in item.entries() {
            if let ClipboardEntry::ExternalPaths(ext_paths) = entry {
                for path in ext_paths.paths() {
                    if path.is_file() && file_io::is_supported_image_file(path) {
                        let (alt, url) =
                            file_io::format_local_image_markdown_link(path, doc_path, ws_dir);
                        uploads.push(PendingUploadItem {
                            local_markdown_url: url.clone(),
                            local_file_path: path.clone(),
                        });
                        images.push((alt, url));
                    }
                }
            }
        }
        if !images.is_empty() {
            return Ok((images, None, uploads));
        }

        // 3) 内联 `data:image/...;base64,...` 文本直接落盘为本地图片文件，避免超长 Base64 污染正文
        if let Some(text) = item.text() {
            let trimmed = text.trim();
            if let Some((ext, bytes)) = image_engine::parse_data_uri_image(trimmed) {
                let transcode = matches!(ext, "bmp" | "tiff");
                let saved =
                    file_io::save_pasted_image(&bytes, ext, transcode, doc_path, ws_dir)
                        .map_err(|err| format!("保存 Data URI 图片失败: {err}"))?;
                let hint = saved
                    .saved_path
                    .parent()
                    .and_then(|p| p.file_name())
                    .and_then(|s| s.to_str())
                    .map(str::to_owned);
                let upload = PendingUploadItem {
                    local_markdown_url: saved.markdown_url.clone(),
                    local_file_path: saved.saved_path,
                };
                return Ok((vec![(saved.alt, saved.markdown_url)], hint, vec![upload]));
            }

            // 4) 仅在预览态 / 显式粘贴图片时，识别剪贴板里的单行本地图片路径
            if allow_plain_path
                && !trimmed.is_empty()
                && !trimmed.contains('\n')
                && !trimmed.contains('\r')
            {
                let unquoted = unquote_local_image_path(trimmed);
                let candidate = PathBuf::from(unquoted);
                let resolved = if candidate.is_file() {
                    Some(candidate)
                } else if unquoted.contains("%20") {
                    let decoded = PathBuf::from(unquoted.replace("%20", " "));
                    decoded.is_file().then_some(decoded)
                } else {
                    None
                };
                if let Some(path) = resolved {
                    if file_io::is_supported_image_file(&path) {
                        let (alt, url) =
                            file_io::format_local_image_markdown_link(&path, doc_path, ws_dir);
                        let upload = PendingUploadItem {
                            local_markdown_url: url.clone(),
                            local_file_path: path,
                        };
                        return Ok((vec![(alt, url)], None, vec![upload]));
                    }
                }
            }
        }

        Ok((Vec::new(), None, Vec::new()))
    }

    /// 将一张或多张已准备好的 `(alt, markdown_url)` 图片插入当前文档并即时触发渲染；
    /// 若已启用云端图床（GitHub / 腾讯云 COS / 阿里云 OSS），后台异步上传并在完成后无缝替换为云端链接。
    fn insert_pasted_images(
        &mut self,
        images: Vec<(String, String)>,
        saved_dir_hint: Option<String>,
        uploads: Vec<PendingUploadItem>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if images.is_empty() {
            return;
        }
        self.open_menu = None;
        if self.welcome {
            self.suggested_save_name = None;
            self.replace_document(Document::from_bytes(b"\n\n"), window, cx);
        }

        let snippets: Vec<String> = images
            .iter()
            .map(|(alt, url)| format!("![{alt}]({url})"))
            .collect();
        let payload = snippets.join("\n\n");
        let cloud_enabled =
            self.settings.image_bed_provider != ImageBedProvider::Local && !uploads.is_empty();

        let toast_msg = if images.len() == 1 {
            if let Some(dir) = saved_dir_hint.as_deref() {
                format!("✓ 已粘贴图片：{}（已保存至 {dir}）", images[0].0)
            } else {
                format!("✓ 已插入图片：{}", images[0].0)
            }
        } else if let Some(dir) = saved_dir_hint.as_deref() {
            format!("✓ 已粘贴 {} 张图片（已保存至 {dir}）", images.len())
        } else {
            format!("✓ 已插入 {} 张图片", images.len())
        };

        if let Some(ix) = self.active_block {
            let cur_val = self.input.read(cx).value().to_string();
            if cur_val.trim().is_empty() && self.view_mode == ViewMode::Live {
                // 空块 + 流式模式：写入后直接提交渲染，用户粘贴截图立刻所见即所得。
                self.input
                    .update(cx, |state, cx| state.set_value(payload, &mut *window, cx));
                self.commit_active_block(Some(window), cx);
                let landed = self.selected_block.unwrap_or(ix);
                self.scroll_handle
                    .scroll_to_item(landed, ScrollStrategy::Center);
            } else {
                self.input
                    .update(cx, |state, cx| state.replace(payload, &mut *window, cx));
                if cloud_enabled {
                    // 已启用图床时先写回文档并渲染，确保后台上传完成后能精准回写替换云端 URL。
                    self.commit_active_block(Some(window), cx);
                } else {
                    let next_val = self.input.read(cx).value().to_string();
                    let lines = next_val.lines().count().max(1);
                    let base_h = self.base_heights.get(ix).copied().unwrap_or(140.0);
                    let active_h = ((lines as f32) * 21.0 + 96.0)
                        .clamp(140.0, 620.0)
                        .max(base_h.min(620.0));
                    self.set_item_height(ix, active_h);
                    let handle = self.input.read(cx).focus_handle(cx);
                    handle.focus(window, cx);
                }
            }
        } else if self.doc.block_count() > 0 {
            let target = self
                .selected_block
                .unwrap_or_else(|| self.doc.block_count().saturating_sub(1))
                .min(self.doc.block_count().saturating_sub(1));
            if self.doc.edit_text(target).trim().is_empty() {
                self.commit_block_body(target, &payload, cx);
                self.selected_block = Some(target);
                self.scroll_handle
                    .scroll_to_item(target, ScrollStrategy::Center);
            } else {
                let (new_ix, inserted) = self.doc.insert_blocks_after(Some(target), &payload);
                self.splice_heights(new_ix, 0, inserted);
                self.parsed_cache.clear();
                self.refresh_headings_after_edit(new_ix, 0, inserted, false);
                let last_ix = (new_ix + inserted.saturating_sub(1))
                    .min(self.doc.block_count().saturating_sub(1));
                self.selected_block = Some(last_ix);
                self.scroll_handle
                    .scroll_to_item(new_ix, ScrollStrategy::Center);
            }
        }

        if saved_dir_hint.is_some() {
            self.refresh_folder_tree(cx);
        }
        self.show_toast(toast_msg, false);
        if cloud_enabled {
            self.spawn_cloud_uploads(uploads, cx);
        }
        cx.notify();
    }

    /// 后台异步上传图片到当前配置的图床；上传成功后预热本地远程缓存并无感替换文档链接，失败保留本地图片。
    fn spawn_cloud_uploads(&mut self, items: Vec<PendingUploadItem>, cx: &mut Context<Self>) {
        if items.is_empty() || self.settings.image_bed_provider == ImageBedProvider::Local {
            return;
        }
        let settings_snap = self.settings.clone();
        let provider_label = settings_snap.image_bed_provider.label();
        self.show_toast(
            format!("☁ 正在上传 {} 张图片至 {provider_label} …", items.len()),
            false,
        );
        let executor = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            let outcomes: Vec<(String, Result<String, String>)> = executor
                .spawn(async move {
                    let mut out = Vec::with_capacity(items.len());
                    for item in items {
                        let ext = item
                            .local_file_path
                            .extension()
                            .and_then(|e| e.to_str())
                            .unwrap_or("png")
                            .to_owned();
                        let res = std::fs::read(&item.local_file_path)
                            .map_err(|e| format!("读取本地图片失败: {e}"))
                            .and_then(|bytes| {
                                let url =
                                    uploader::upload_image_bytes(&settings_snap, &ext, &bytes)?;
                                // 预写入远程图片磁盘缓存：替换链接后 0ms 直出、不重复下载！
                                image_engine::seed_remote_cache(&url, &bytes);
                                Ok(url)
                            });
                        out.push((item.local_markdown_url, res));
                    }
                    out
                })
                .await;

            this.update(cx, |this, cx| {
                let mut ok_count = 0usize;
                let mut last_url = String::new();
                let mut first_err: Option<String> = None;

                for (local_url, res) in outcomes {
                    match res {
                        Ok(remote_url) => {
                            let needle = format!("]({local_url})");
                            let repl = format!("]({remote_url})");
                            let (hits, _, _) = this.doc.search_blocks(&needle, 256);
                            for &b_ix in hits.iter().rev() {
                                let raw = this.doc.block_text(b_ix);
                                let updated = raw.replace(&needle, &repl);
                                if updated != raw {
                                    let _ = this.doc.replace_block(b_ix, &updated);
                                }
                            }
                            ok_count += 1;
                            last_url = remote_url;
                        }
                        Err(err) => {
                            if first_err.is_none() {
                                first_err = Some(err);
                            }
                        }
                    }
                }

                if ok_count > 0 {
                    this.parsed_cache.clear();
                    this.rebuild_all_heights();
                }

                if let Some(err) = first_err {
                    if ok_count > 0 {
                        this.show_toast(
                            format!(
                                "⚠ 已上传 {ok_count} 张至 {provider_label}，部分失败（已保留本地图）: {err}"
                            ),
                            true,
                        );
                    } else {
                        this.show_toast(
                            format!("⚠ {provider_label} 上传失败（已保留本地图片）: {err}"),
                            true,
                        );
                    }
                } else if ok_count == 1 {
                    this.show_toast(
                        format!("✓ 已上传至 {provider_label}：{}", truncate(&last_url, 64)),
                        false,
                    );
                } else if ok_count > 1 {
                    this.show_toast(
                        format!("✓ 已成功上传 {ok_count} 张图片至 {provider_label}"),
                        false,
                    );
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// 尝试在源码编辑卡片内拦截剪贴板粘贴（供 `Paste` action / `capture_key_down` / 冒泡兜底调用）：
    /// 1) 剪贴板含图片时直接落盘并插入渲染；
    /// 2) 流式模式下，若当前编辑块为空且粘贴的是多段/结构化 Markdown（含标题、列表、表格、分割线等），
    ///    直接写入并提交渲染，避免几百行 Markdown 挤在未提交的原始输入框里；
    /// 3) 其余纯文本仍交由 `Textarea` 原生粘贴。
    /// Linux（Wayland / X11）剪贴板截图兜底落盘与上传（兼容 `wl-paste` / `xclip`）。
    #[cfg(target_os = "linux")]
    fn try_paste_linux_external_clipboard_image(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(png_bytes) = file_io::read_linux_clipboard_image_png() else {
            return false;
        };
        let doc_path = self.doc.path();
        let ws_dir = self.workspace_folder.as_deref();
        match file_io::save_pasted_image(&png_bytes, "png", false, doc_path, ws_dir) {
            Ok(saved) => {
                let hint = saved
                    .saved_path
                    .parent()
                    .and_then(|p| p.file_name())
                    .and_then(|s| s.to_str())
                    .map(str::to_owned);
                let upload = PendingUploadItem {
                    local_markdown_url: saved.markdown_url.clone(),
                    local_file_path: saved.saved_path,
                };
                self.last_image_paste_at = Some(Instant::now());
                self.insert_pasted_images(
                    vec![(saved.alt, saved.markdown_url)],
                    hint,
                    vec![upload],
                    window,
                    cx,
                );
                true
            }
            Err(err) => {
                self.last_image_paste_at = Some(Instant::now());
                self.show_toast(format!("保存剪贴板图片失败: {err}"), true);
                cx.notify();
                true
            }
        }
    }

    fn try_intercept_active_paste(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if let Some(at) = self.last_image_paste_at {
            if at.elapsed() < Duration::from_millis(80) {
                return true;
            }
        }
        let Some(item) = cx.read_from_clipboard() else {
            #[cfg(target_os = "linux")]
            if self.try_paste_linux_external_clipboard_image(window, cx) {
                return true;
            }
            return false;
        };
        match self.collect_pasted_images_from_item(&item, false) {
            Ok((images, hint, uploads)) if !images.is_empty() => {
                self.last_image_paste_at = Some(Instant::now());
                self.insert_pasted_images(images, hint, uploads, window, cx);
                return true;
            }
            Ok(_) => {}
            Err(err) => {
                self.last_image_paste_at = Some(Instant::now());
                self.show_toast(err, true);
                cx.notify();
                return true;
            }
        }
        #[cfg(target_os = "linux")]
        if item.text().is_none() && self.try_paste_linux_external_clipboard_image(window, cx) {
            return true;
        }

        if let Some(ix) = self.active_block {
            if self.view_mode == ViewMode::Live
                && self.input.read(cx).value().trim().is_empty()
            {
                if let Some(raw_text) = item.text() {
                    let normalized = formatting::normalize_standalone_display_math(
                        &raw_text.replace("\r\n", "\n").replace('\r', "\n"),
                    );
                    if is_structured_multiline_markdown(&normalized) {
                        self.last_image_paste_at = Some(Instant::now());
                        let end_pos = normalized.len();
                        self.input.update(cx, |state, cx| {
                            state.set_value(normalized.clone(), &mut *window, cx);
                        });
                        self.record_active_discrete_step(normalized, end_pos);
                        self.commit_active_block(Some(window), cx);
                        self.selected_block =
                            Some(ix.min(self.doc.block_count().saturating_sub(1)));
                        self.scroll_handle
                            .scroll_to_item(ix, ScrollStrategy::Top);
                        self.show_toast(
                            "✓ 已粘贴并渲染 Markdown 内容（单击任意段落可编辑源码，Ctrl+Z 撤销）",
                            false,
                        );
                        cx.notify();
                        return true;
                    }
                }
            }
        }
        false
    }

    /// 通用剪贴板粘贴（预览态 Ctrl/Cmd+V、Shift+Insert、菜单「粘贴 / 粘贴剪贴板图片」）：
    /// 优先识别图片（含单行本地图片路径），否则按纯文本 / Markdown 段落粘贴。
    fn paste_from_clipboard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_menu = None;
        if let Some(at) = self.last_image_paste_at {
            if at.elapsed() < Duration::from_millis(80) {
                return;
            }
        }
        let Some(item) = cx.read_from_clipboard() else {
            #[cfg(target_os = "linux")]
            if self.try_paste_linux_external_clipboard_image(window, cx) {
                return;
            }
            self.show_toast("剪贴板为空", false);
            cx.notify();
            return;
        };
        match self.collect_pasted_images_from_item(&item, self.active_block.is_none()) {
            Ok((images, hint, uploads)) if !images.is_empty() => {
                self.last_image_paste_at = Some(Instant::now());
                self.insert_pasted_images(images, hint, uploads, window, cx);
                return;
            }
            Ok(_) => {}
            Err(err) => {
                self.last_image_paste_at = Some(Instant::now());
                self.show_toast(err, true);
                cx.notify();
                return;
            }
        }

        let Some(raw_text) = item.text() else {
            #[cfg(target_os = "linux")]
            let _ = self.try_paste_linux_external_clipboard_image(window, cx);
            return;
        };
        let normalized = formatting::normalize_standalone_display_math(
            &raw_text.replace("\r\n", "\n").replace('\r', "\n"),
        );
        if normalized.is_empty() {
            return;
        }
        if self.welcome {
            self.suggested_save_name = None;
            self.replace_document(Document::from_bytes(b"\n\n"), window, cx);
        }

        if let Some(ix) = self.active_block {
            if self.view_mode == ViewMode::Live
                && self.input.read(cx).value().trim().is_empty()
                && is_structured_multiline_markdown(&normalized)
            {
                self.last_image_paste_at = Some(Instant::now());
                let end_pos = normalized.len();
                self.input.update(cx, |state, cx| {
                    state.set_value(normalized.clone(), &mut *window, cx);
                });
                self.record_active_discrete_step(normalized, end_pos);
                self.commit_active_block(Some(window), cx);
                self.selected_block = Some(ix.min(self.doc.block_count().saturating_sub(1)));
                self.scroll_handle.scroll_to_item(ix, ScrollStrategy::Top);
                self.show_toast("✓ 已粘贴并渲染 Markdown 内容", false);
                cx.notify();
                return;
            }
            self.sync_active_draft_history(cx);
            self.input
                .update(cx, |state, cx| state.replace(normalized, &mut *window, cx));
            let next_val = self.input.read(cx).value().to_string();
            let next_cur = self.input.read(cx).cursor();
            self.record_active_discrete_step(next_val.clone(), next_cur);
            let lines = next_val.lines().count().max(1);
            let base_h = self.base_heights.get(ix).copied().unwrap_or(172.0);
            let active_h = if self.view_mode == ViewMode::Source {
                self.source_editor_and_row_height(ix, &next_val, self.last_source_content_w)
                    .1
            } else {
                ((lines as f32) * 21.0 + 124.0)
                    .clamp(172.0, 650.0)
                    .max(base_h.min(650.0))
            };
            self.set_item_height(ix, active_h);
            let handle = self.input.read(cx).focus_handle(cx);
            handle.focus(window, cx);
            cx.notify();
            return;
        }

        if self.doc.block_count() == 0 {
            return;
        }
        let target = self
            .selected_block
            .unwrap_or_else(|| self.doc.block_count().saturating_sub(1))
            .min(self.doc.block_count().saturating_sub(1));
        let scroll_strategy = if normalized.contains('\n') {
            ScrollStrategy::Top
        } else {
            ScrollStrategy::Center
        };
        if self.doc.edit_text(target).trim().is_empty() {
            self.commit_block_body(target, &normalized, cx);
            self.selected_block = Some(target);
            self.scroll_handle.scroll_to_item(target, scroll_strategy);
        } else {
            let maybe_heading = text_may_contain_heading(&normalized);
            let (new_ix, inserted) = self.doc.insert_blocks_after(Some(target), &normalized);
            self.splice_heights(new_ix, 0, inserted);
            self.parsed_cache.clear();
            self.refresh_headings_after_edit(new_ix, 0, inserted, maybe_heading);
            let landed = if inserted > 1 {
                new_ix
            } else {
                (new_ix + inserted.saturating_sub(1))
                    .min(self.doc.block_count().saturating_sub(1))
            };
            self.selected_block = Some(landed);
            self.scroll_handle.scroll_to_item(new_ix, scroll_strategy);
        }
        self.show_toast("✓ 已从剪贴板粘贴内容", false);
        cx.notify();
    }

    /// 菜单「格式 -> 从剪贴板粘贴图片」专用入口：若剪贴板无图片则给出明确引导提示。
    fn paste_image_from_clipboard_action(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_menu = None;
        let Some(item) = cx.read_from_clipboard() else {
            #[cfg(target_os = "linux")]
            if self.try_paste_linux_external_clipboard_image(window, cx) {
                return;
            }
            self.show_toast("剪贴板为空，请先截图或复制图片文件", false);
            cx.notify();
            return;
        };
        match self.collect_pasted_images_from_item(&item, true) {
            Ok((images, hint, uploads)) if !images.is_empty() => {
                self.last_image_paste_at = Some(Instant::now());
                self.insert_pasted_images(images, hint, uploads, window, cx);
            }
            Ok(_) => {
                #[cfg(target_os = "linux")]
                if self.try_paste_linux_external_clipboard_image(window, cx) {
                    return;
                }
                self.show_toast(
                    "剪贴板中未检测到图片（可直接截图或复制图片文件后按 Ctrl+V）",
                    false,
                );
                cx.notify();
            }
            Err(err) => {
                self.show_toast(err, true);
                cx.notify();
            }
        }
    }

    /// 处理拖放到窗口的外部文件 / 文件夹：图片直接嵌入，文件夹打开到侧栏，其余文档打开/导入。
    fn handle_dropped_paths(
        &mut self,
        paths: &ExternalPaths,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let all = paths.paths();
        if all.is_empty() {
            return;
        }
        let doc_path = self.doc.path();
        let ws_dir = self.workspace_folder.as_deref();
        let mut images = Vec::new();
        let mut uploads = Vec::new();
        for p in all {
            if p.is_file() && file_io::is_supported_image_file(p) {
                let (alt, url) = file_io::format_local_image_markdown_link(p, doc_path, ws_dir);
                uploads.push(PendingUploadItem {
                    local_markdown_url: url.clone(),
                    local_file_path: p.clone(),
                });
                images.push((alt, url));
            }
        }
        if !images.is_empty() {
            self.insert_pasted_images(images, None, uploads, window, cx);
            return;
        }
        let first = &all[0];
        if first.is_dir() {
            self.set_workspace_folder(first.clone(), window, cx);
        } else if first.is_file() {
            self.request_action(PendingAction::OpenPath(first.clone()), window, cx);
        }
    }

    /// 用新文档替换当前文档，并重置所有派生状态。
    fn replace_document(&mut self, doc: Document, window: &mut Window, cx: &mut Context<Self>) {
        self.doc = doc;
        self.active_block = None;
        self.selected_block = if self.doc.block_count() > 0 { Some(0) } else { None };
        self.welcome = false;
        self.formula_modal = None;
        self.image_modal = None;
        self.pending_action = None;
        self.allow_close_without_prompt = false;
        self.open_menu = None;
        self.clear_scrollbar_drag();
        self.clear_canvas_selection();
        self.active_history = None;
        self.fence_popup = None;
        self.dismissed_fence_key = None;
        self.visible_row_bounds.borrow_mut().clear();
        self.parsed_cache.clear();
        self.formulas.clear();
        self.formula_errors.clear();
        self.pending.clear();
        self.image_errors.clear();
        self.pending_images.clear();
        self.last_image_prefetch_anchor = None;
        self.lookahead_image_targets.clear();
        self.prefetch_horizon_block.store(40, Ordering::Relaxed);
        self.matches.clear();
        self.match_set.clear();
        self.match_total_hits = 0;
        self.match_cursor = 0;
        self.last_query.clear();
        self.visible_window.0.store(0, Ordering::Relaxed);
        self.visible_window.1.store(40, Ordering::Relaxed);
        self.refresh_headings();
        self.rebuild_all_heights();
        self.scroll_handle.scroll_to_item(0, ScrollStrategy::Top);
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    /// 新建空白文稿并立即激活第 0 块，让用户开箱就能直接打字。
    fn new_document_now(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.suggested_save_name = None;
        self.replace_document(Document::from_bytes(b"\n\n"), window, cx);
        self.activate_block(0, window, cx);
        self.show_toast("已新建空白文稿 — 直接输入 Markdown，Esc 完成渲染", false);
    }

    /// 打开内置交互功能演示文档。
    fn load_showcase_now(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.suggested_save_name = None;
        let doc = Document::showcase_document();
        self.replace_document(doc, window, cx);
        self.show_toast("已载入交互演示文稿 — 可点击任务框、复制代码或双击公式 2x 放大", false);
    }

    /// 生成并加载 50MB 压测文档（内置体验）。
    fn load_stress_now(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let path = settings::effective_temp_dir().join("velo-md-50mb-stress.md");
        if let Err(err) = crate::stress_gen::generate(&path) {
            self.show_toast(format!("生成 50MB 压测文档失败: {err}"), true);
            cx.notify();
            return;
        }
        match Document::open(&path) {
            Ok(doc) => {
                let ms = doc.stats.total_ms;
                let blocks = doc.block_count();
                self.suggested_save_name = None;
                self.replace_document(doc, window, cx);
                self.sidebar_tab = 2;
                self.sidebar_scroll.set_offset(Point::new(px(0.0), px(0.0)));
                self.show_toast(
                    format!(
                        "50MB 压测已就绪：{} 块 · 加载 {:.1}ms（可切换左侧栏「指标」极速跳行）",
                        format_commas(blocks),
                        ms
                    ),
                    false,
                );
            }
            Err(err) => {
                self.show_toast(format!("打开压测文档失败: {err}"), true);
                cx.notify();
            }
        }
    }

    /// 保存：有路径直接原子写回，没有路径走另存为。返回是否成功落盘。
    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        self.open_menu = None;
        let resume_source = if self.view_mode == ViewMode::Source {
            self.active_block.map(|_| self.input.read(cx).cursor())
        } else {
            None
        };
        self.commit_active_block(Some(window), cx);
        if self.doc.path().is_none() {
            return self.save_as(window, cx);
        }
        match self.doc.save() {
            Ok(()) => {
                let name = self
                    .doc
                    .path()
                    .and_then(|p| p.file_name())
                    .and_then(|s| s.to_str())
                    .unwrap_or("文档")
                    .to_owned();
                if let Some(cur) = resume_source {
                    if self.doc.block_count() > 0 {
                        let target = self
                            .selected_block
                            .unwrap_or(0)
                            .min(self.doc.block_count() - 1);
                        self.activate_block_with_cursor(target, Some(cur), window, cx);
                    }
                }
                self.show_toast(format!("✓ 已原子保存至 {name}"), false);
                cx.notify();
                true
            }
            Err(err) => {
                self.show_toast(format!("保存失败: {err}"), true);
                cx.notify();
                false
            }
        }
    }

    /// 另存为。返回是否成功落盘。
    fn save_as(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        self.open_menu = None;
        self.commit_active_block(Some(window), cx);
        let default_name = self
            .doc
            .path()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            .map(str::to_owned)
            .or_else(|| self.suggested_save_name.clone())
            .unwrap_or_else(|| "untitled.md".to_owned());
        let mut dialog = rfd::FileDialog::new()
            .set_title("另存为 Markdown")
            .add_filter("Markdown", &["md", "markdown"])
            .set_file_name(&default_name);
        if let Some(dir) = self
            .doc
            .path()
            .and_then(|p| p.parent())
            .filter(|p| !p.as_os_str().is_empty())
            .map(PathBuf::from)
            .or_else(|| self.workspace_folder.clone())
        {
            dialog = dialog.set_directory(dir);
        }
        let picked = dialog.save_file();
        let Some(path) = picked else {
            return false;
        };
        match self.doc.save_as(&path) {
            Ok(()) => {
                file_io::push_recent_file(&mut self.recent_files, &path);
                self.suggested_save_name = None;
                self.refresh_folder_tree(cx);
                let name = path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("文档")
                    .to_owned();
                self.show_toast(format!("✓ 已另存为 {name}"), false);
                cx.notify();
                true
            }
            Err(err) => {
                self.show_toast(format!("另存为失败: {err}"), true);
                cx.notify();
                false
            }
        }
    }

    /// 切换三态视图模式（源码 / 分栏 / 流式）并按需提交草稿、重算行高与自动进入源码直编。
    fn set_view_mode(&mut self, mode: ViewMode, window: &mut Window, cx: &mut Context<Self>) {
        self.open_menu = None;
        if self.view_mode == mode {
            cx.notify();
            return;
        }
        let anchor = self.active_block.or(self.selected_block);
        self.commit_active_block(Some(window), cx);
        self.clear_canvas_selection();
        self.clear_scrollbar_drag();
        self.vertical_goal_x = None;
        self.view_mode = mode;
        self.last_source_content_w = self.source_content_width(window);
        self.last_preview_content_w = self.preview_content_width(window);
        if mode == ViewMode::Split {
            let (_, left_w, _, _, _) = self.split_pane_metrics(window);
            self.last_split_left_w = left_w;
        }
        self.rebuild_all_heights();
        if mode == ViewMode::Source && !self.welcome && self.doc.block_count() > 0 {
            let target = anchor
                .unwrap_or_else(|| self.visible_window.0.load(Ordering::Relaxed))
                .min(self.doc.block_count() - 1);
            self.activate_block_with_cursor(target, Some(0), window, cx);
        } else {
            cx.notify();
        }
    }

    // ------------------------------------------------------------ 快捷格式与块级排版操作

    fn apply_inline_action(&mut self, fmt: InlineFormat, window: &mut Window, cx: &mut Context<Self>) {
        self.open_menu = None;
        if self.welcome || self.doc.block_count() == 0 {
            return;
        }
        if self.active_block.is_some() {
            self.sync_active_draft_history(cx);
            let val = self.input.read(cx).value().to_string();
            let sel = self.input.read(cx).selected_range();
            let s = formatting::clamp_char_boundary(&val, sel.start);
            let e = formatting::clamp_char_boundary(&val, sel.end).max(s);
            if s == e && matches!(fmt, InlineFormat::Clear) {
                let cleaned = formatting::strip_inline_markers(&val);
                self.input
                    .update(cx, |state, cx| state.set_value(cleaned, &mut *window, cx));
            } else {
                let rep = formatting::inline_replacement_for_selection(&val[s..e], fmt);
                self.input
                    .update(cx, |state, cx| state.replace(rep, &mut *window, cx));
            }
            let next_val = self.input.read(cx).value().to_string();
            let next_cur = self.input.read(cx).cursor();
            self.record_active_discrete_step(next_val, next_cur);
            let handle = self.input.read(cx).focus_handle(cx);
            handle.focus(window, cx);
            cx.notify();
            return;
        }

        let target = self
            .selected_block
            .unwrap_or(0)
            .min(self.doc.block_count().saturating_sub(1));
        if matches!(fmt, InlineFormat::Clear) {
            let body = self.doc.edit_text(target);
            let cleaned = formatting::strip_inline_markers(&body);
            self.commit_block_body(target, &cleaned, cx);
            self.show_toast("✓ 已清除当前块行内格式标记", false);
            return;
        }

        self.activate_block(target, window, cx);
        let rep = formatting::inline_replacement_for_selection("", fmt);
        self.input
            .update(cx, |state, cx| state.replace(rep, &mut *window, cx));
        let handle = self.input.read(cx).focus_handle(cx);
        handle.focus(window, cx);
        cx.notify();
    }

    fn apply_block_action(&mut self, fmt: BlockFormat, window: &mut Window, cx: &mut Context<Self>) {
        self.open_menu = None;
        if self.welcome || self.doc.block_count() == 0 {
            return;
        }
        if let Some(ix) = self.active_block {
            self.sync_active_draft_history(cx);
            let body = self.input.read(cx).value().to_string();
            match formatting::apply_block_format(&body, fmt) {
                BlockOutcome::ModifyCurrent(next) => {
                    let active_h = if self.view_mode == ViewMode::Source {
                        self.source_editor_and_row_height(ix, &next, self.last_source_content_w).1
                    } else {
                        let lines = next.split('\n').count().max(1);
                        let base_h = self.base_heights.get(ix).copied().unwrap_or(172.0);
                        ((lines as f32) * 21.0 + 124.0)
                            .clamp(172.0, 650.0)
                            .max(base_h.min(650.0))
                    };
                    let next_cur = next.len();
                    self.input
                        .update(cx, |state, cx| state.set_value(next.clone(), &mut *window, cx));
                    self.record_active_discrete_step(next, next_cur);
                    self.set_item_height(ix, active_h);
                    let handle = self.input.read(cx).focus_handle(cx);
                    handle.focus(window, cx);
                    cx.notify();
                }
                BlockOutcome::InsertNew(tpl) => {
                    let committed = self.commit_active_block(None, cx);
                    self.insert_template_after(committed, &tpl, fmt != BlockFormat::HorizontalRule, window, cx);
                }
            }
            return;
        }

        let target = self
            .selected_block
            .unwrap_or(0)
            .min(self.doc.block_count().saturating_sub(1));
        let body = self.doc.edit_text(target);
        let was_empty = body.trim().is_empty();
        match formatting::apply_block_format(&body, fmt) {
            BlockOutcome::ModifyCurrent(next) => {
                self.commit_block_body(target, &next, cx);
                if was_empty
                    && matches!(
                        fmt,
                        BlockFormat::CodeBlock | BlockFormat::MathBlock | BlockFormat::Table
                    )
                {
                    self.activate_block(target, window, cx);
                }
            }
            BlockOutcome::InsertNew(tpl) => {
                self.insert_template_after(
                    Some(target),
                    &tpl,
                    fmt != BlockFormat::HorizontalRule,
                    window,
                    cx,
                );
            }
        }
    }

    fn insert_template_after(
        &mut self,
        after: Option<usize>,
        tpl: &str,
        activate: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let new_ix = self.doc.insert_block_after(after, tpl);
        self.splice_heights(new_ix, 0, 1);
        self.parsed_cache.clear();
        self.refresh_headings_after_edit(new_ix, 0, 1, text_may_contain_heading(tpl));
        self.selected_block = Some(new_ix);
        self.scroll_handle
            .scroll_to_item(new_ix, ScrollStrategy::Center);
        if activate {
            self.activate_block(new_ix, window, cx);
        } else {
            cx.notify();
        }
    }

    /// 直接把新正文写回第 `ix` 块（保留原有空行分隔符并增量更新行高与大纲）。
    fn commit_block_body(&mut self, ix: usize, new_body: &str, cx: &mut Context<Self>) {
        if ix >= self.doc.block_count() {
            return;
        }
        let raw = self.doc.block_text(ix);
        let body = raw.trim_end_matches(&['\n', '\r'][..]);
        let separator = &raw[body.len()..];
        let new_text = if separator.is_empty() {
            format!("{new_body}\n\n")
        } else {
            format!("{new_body}{separator}")
        };
        let maybe_heading =
            text_may_contain_heading(&raw) || text_may_contain_heading(&new_text);
        if let Some(edit) = self.doc.replace_block(ix, &new_text) {
            self.splice_heights(ix, 1, edit.new_blocks);
            self.parsed_cache.clear();
            self.refresh_headings_after_edit(ix, 1, edit.new_blocks, maybe_heading);
            cx.notify();
        }
    }

    // ------------------------------------------------------------ 增量行高与 AST 缓存

    /// 纯源码模式字号与行高（与用户自定义排版字号联动）。
    fn source_metrics(&self) -> (f32, f32) {
        let tm = self.settings.typography_metrics();
        let font_px = (tm.body_size() - 0.5).clamp(12.0, 25.0);
        let line_h = (font_px * 1.56).round().max(19.0);
        (font_px, line_h)
    }

    /// 计算纯源码模式居中栏内部可用文本宽度（逻辑像素）。
    fn source_content_width(&self, window: &Window) -> f32 {
        let win_w = window.viewport_size().width.as_f32();
        let sidebar_w = if self.sidebar_open && !self.zen_mode {
            SIDEBAR_WIDTH + 1.0
        } else {
            0.0
        };
        let canvas_w = (win_w - sidebar_w - 16.0).max(260.0);
        let col_outer = (canvas_w - 32.0).clamp(220.0, SOURCE_COLUMN_WIDTH);
        (col_outer - 24.0).max(160.0)
    }

    /// 纯源码模式下块尾视觉留白：4096B 硬切续块零缝隙衔接，普通空行分块保留自然段距。
    fn source_trailing_gap(&self, ix: usize) -> f32 {
        if self.doc.hard_splits.get(ix).copied().unwrap_or(false) {
            0.0
        } else {
            (self.source_metrics().1 * 0.72).round()
        }
    }

    fn char_visual_width(ch: char, font_px: f32) -> f32 {
        if ch == '\t' {
            font_px * 2.4
        } else if ch.is_ascii() {
            font_px * 0.60
        } else {
            font_px * 1.05
        }
    }

    /// 将文本按硬换行与视觉软折行切分为有效 UTF-8 字节区间（保留末尾 `\n` 产生的空行）。
    fn source_visual_lines(text: &str, avail_w: f32, font_px: f32) -> Vec<Range<usize>> {
        let eff_w = (avail_w * 0.94).max(48.0);
        let mut out = Vec::new();
        let mut line_start = 0usize;
        for raw_line in text.split('\n') {
            let trimmed = raw_line.strip_suffix('\r').unwrap_or(raw_line);
            let line_end = line_start + trimmed.len();
            if trimmed.is_empty() {
                out.push(line_start..line_end);
            } else {
                let mut row_start = line_start;
                let mut cur_w = 0.0f32;
                for (rel_off, ch) in trimmed.char_indices() {
                    let ch_w = Self::char_visual_width(ch, font_px);
                    if cur_w + ch_w > eff_w && cur_w > 0.0 {
                        let split_at = line_start + rel_off;
                        out.push(row_start..split_at);
                        row_start = split_at;
                        cur_w = ch_w;
                    } else {
                        cur_w += ch_w;
                    }
                }
                out.push(row_start..line_end);
            }
            line_start += raw_line.len() + 1;
        }
        if out.is_empty() {
            out.push(0..0);
        }
        out
    }

    fn visual_width_of_slice(slice: &str, font_px: f32) -> f32 {
        slice
            .chars()
            .filter(|&c| c != '\r' && c != '\n')
            .map(|c| Self::char_visual_width(c, font_px))
            .sum()
    }

    /// 给定目标视觉行与水平像素偏移 `target_x`，定位最接近的合法 UTF-8 字符边界字节偏移。
    fn byte_offset_at_visual_x(
        text: &str,
        row: Range<usize>,
        target_x: f32,
        font_px: f32,
    ) -> usize {
        let start = formatting::clamp_char_boundary(text, row.start.min(text.len()));
        let end = formatting::clamp_char_boundary(text, row.end.min(text.len())).max(start);
        if target_x <= 0.5 || start == end {
            return start;
        }
        let mut acc_w = 0.0f32;
        for (rel_off, ch) in text[start..end].char_indices() {
            let ch_w = Self::char_visual_width(ch, font_px);
            if acc_w + ch_w * 0.5 >= target_x {
                return start + rel_off;
            }
            acc_w += ch_w;
        }
        end
    }

    fn visual_row_for_cursor(vlines: &[Range<usize>], cursor: usize) -> usize {
        for (idx, r) in vlines.iter().enumerate() {
            if cursor < r.end {
                return idx;
            }
            if cursor == r.end {
                if idx + 1 == vlines.len() || vlines[idx + 1].start > r.end {
                    return idx;
                }
            }
        }
        vlines.len().saturating_sub(1)
    }

    /// 计算纯源码模式下单块的 `(文本区高度, 整行含段距高度)`，非激活态与激活态共享同一套几何公式实现 0px 跳动。
    fn source_editor_and_row_height(&self, ix: usize, text: &str, avail_w: f32) -> (f32, f32) {
        let (font_px, line_h) = self.source_metrics();
        let vrows = Self::source_visual_lines(text, avail_w, font_px).len().max(1);
        let editor_h = (vrows as f32) * line_h + 6.0;
        let gap = self.source_trailing_gap(ix);
        let row_h = (editor_h + gap).clamp(line_h + 6.0, 4800.0);
        (editor_h, row_h)
    }

    fn maybe_sync_source_block_height(&mut self, ix: usize, body: &str, source_w: f32) -> bool {
        if self.active_block == Some(ix) || self.view_mode != ViewMode::Source {
            return false;
        }
        let (_, target_h) = self.source_editor_and_row_height(ix, body, source_w);
        let current = self
            .item_sizes
            .get(ix)
            .map(|s| s.height.as_f32())
            .unwrap_or(0.0);
        if (target_h - current).abs() > 1.5 {
            self.set_item_height(ix, target_h);
            return true;
        }
        false
    }

    fn display_height_for(&self, ix: usize, base_h: f32) -> f32 {
        match self.view_mode {
            ViewMode::Live => base_h,
            ViewMode::Split => (base_h * 1.18 + 14.0).max(52.0),
            ViewMode::Source => {
                if self.doc.block_count() <= 4096 {
                    let body = self.doc.edit_text(ix);
                    return self
                        .source_editor_and_row_height(ix, &body, self.last_source_content_w)
                        .1;
                }
                let (_, line_h) = self.source_metrics();
                let gap = self.source_trailing_gap(ix);
                let lines = self
                    .doc
                    .blocks
                    .get(ix)
                    .map(|b| (b.len() / 80).max(1))
                    .unwrap_or(1);
                ((lines as f32) * line_h + 6.0 + gap).clamp(line_h + 6.0, 4800.0)
            }
        }
    }

    fn rebuild_all_heights(&mut self) {
        let tm = self.settings.typography_metrics();
        self.base_heights = self.doc.estimate_all_heights_with_metrics(tm);
        let active = self.active_block;
        let mut sizes = Vec::with_capacity(self.base_heights.len());
        for (i, &base_h) in self.base_heights.iter().enumerate() {
            let disp = self.display_height_for(i, base_h);
            let h = if Some(i) == active {
                self.active_height_for(i, disp)
            } else {
                disp
            };
            sizes.push(Size::new(px(0.0), px(h)));
        }
        self.item_sizes = Rc::new(sizes);
    }

    fn active_height_for(&self, ix: usize, base_h: f32) -> f32 {
        let text = self.doc.edit_text(ix);
        if self.view_mode == ViewMode::Source {
            return self
                .source_editor_and_row_height(ix, &text, self.last_source_content_w)
                .1;
        }
        let lines = text.split('\n').count().max(1);
        ((lines as f32) * 21.0 + 124.0)
            .clamp(172.0, 650.0)
            .max(base_h.min(650.0))
    }

    /// 计算双栏模式下 `(backdrop_left, left_pane_w, right_pane_w, divider_left_in_backdrop, avail_panes_w)`。
    fn split_pane_metrics(&self, window: &Window) -> (f32, f32, f32, f32, f32) {
        const ROW_PAD_X: f32 = 14.0;
        const DIVIDER_W: f32 = 12.0;
        let bounds = self.scroll_handle.base_handle().bounds();
        let (backdrop_left, backdrop_w) = if bounds.size.width.as_f32() > 100.0 {
            (bounds.origin.x.as_f32(), bounds.size.width.as_f32())
        } else {
            let win_w = window.viewport_size().width.as_f32();
            let sidebar_w = if self.sidebar_open && !self.zen_mode {
                SIDEBAR_WIDTH + 1.0
            } else {
                0.0
            };
            (sidebar_w, (win_w - sidebar_w - 16.0).max(260.0))
        };
        let avail = (backdrop_w - ROW_PAD_X * 2.0 - DIVIDER_W).max(200.0);
        let min_pane = 140.0f32.min(avail * 0.45);
        let ratio = self.split_ratio.clamp(0.22, 0.78);
        let left_pane_w = (avail * ratio)
            .round()
            .clamp(min_pane, (avail - min_pane).max(min_pane));
        let right_pane_w = (avail - left_pane_w).max(min_pane);
        let divider_left = ROW_PAD_X + left_pane_w;
        (backdrop_left, left_pane_w, right_pane_w, divider_left, avail)
    }

    /// 计算当前预览栏的实际内部排版宽度（逻辑像素），随窗口宽度、侧栏开关与分栏拖拽比例自适应。
    fn preview_content_width(&self, window: &Window) -> f32 {
        match self.view_mode {
            ViewMode::Split => {
                let (_, _, right_pane_w, _, _) = self.split_pane_metrics(window);
                (right_pane_w - 26.0).max(120.0)
            }
            ViewMode::Live | ViewMode::Source => {
                let win_w = window.viewport_size().width.as_f32();
                let sidebar_w = if self.sidebar_open && !self.zen_mode {
                    SIDEBAR_WIDTH + 1.0
                } else {
                    0.0
                };
                let canvas_w = (win_w - sidebar_w - 16.0).max(260.0);
                let col_outer = (canvas_w - 32.0).clamp(220.0, COLUMN_WIDTH);
                (col_outer - 26.0).max(180.0)
            }
        }
    }

    fn image_card_height(&self, src: &str, width_hint: Option<f32>) -> f32 {
        let (col_max_w, col_max_h) = self.image_column_limits();
        let scale_factor = self.last_scale_factor;
        let (_source, mkey, key, _target_px_w) = self.resolve_image_keys(src, scale_factor);
        if let Some(meta) = self.image_metas.get(&mkey) {
            let (_, lh) = image_engine::compute_logical_size(
                meta.orig_w,
                meta.orig_h,
                col_max_w,
                col_max_h,
                width_hint,
            );
            lh + 58.0
        } else if let Some(entry) = self.images.peek(&key) {
            let (_, lh) = image_engine::compute_logical_size(
                entry.orig_w,
                entry.orig_h,
                col_max_w,
                col_max_h,
                width_hint,
            );
            lh + 58.0
        } else if self.image_errors.contains_key(&key) {
            108.0
        } else {
            248.0
        }
    }

    /// 精确测量一段行内元素在 `avail_w` 逻辑像素宽度下的视觉折行数与附加图片/公式高度。
    fn measure_inline_metrics(
        &self,
        items: &[InlineItem],
        avail_w: f32,
        font_px: f32,
        bold_base: bool,
    ) -> (usize, f32, bool) {
        if items.is_empty() {
            return (1, 0.0, false);
        }
        let eff_w = (avail_w * 0.88).max(36.0);
        let mut cur_w = 0.0f32;
        let mut lines = 1usize;
        let mut extra_h = 0.0f32;
        let mut has_img = false;
        let mut has_text = false;

        for item in items {
            match item {
                InlineItem::Text { text, style } => {
                    has_text = true;
                    let weight_factor = if bold_base
                        || matches!(
                            style,
                            SpanStyle::Bold | SpanStyle::BoldItalic | SpanStyle::Heading(_)
                        ) {
                        1.06
                    } else {
                        1.0
                    };
                    if matches!(style, SpanStyle::Code) {
                        cur_w += 8.0;
                    }
                    for ch in text.chars() {
                        if ch == '\n' {
                            lines += 1;
                            cur_w = 0.0;
                        } else if ch != '\r' {
                            let ch_w = if ch.is_ascii() {
                                font_px * 0.58
                            } else {
                                font_px * 1.04
                            } * weight_factor;
                            if cur_w + ch_w > eff_w && cur_w > 0.0 {
                                lines += 1;
                                cur_w = ch_w;
                            } else {
                                cur_w += ch_w;
                            }
                        }
                    }
                }
                InlineItem::Math { latex, display } => {
                    has_text = true;
                    let key =
                        typst_engine::formula_key(latex, *display, self.last_scale_factor, self.dark);
                    let (mw, mh) = if let Some(e) = self.formulas.get(&key) {
                        (e.logical_w + 10.0, e.logical_h + 4.0)
                    } else {
                        (
                            (latex.len() as f32 * 7.5 + 18.0).clamp(26.0, 260.0),
                            font_px * 1.4,
                        )
                    };
                    if cur_w + mw > eff_w && cur_w > 0.0 {
                        lines += 1;
                        cur_w = mw;
                    } else {
                        cur_w += mw;
                    }
                    if mh > font_px * 1.65 {
                        extra_h += (mh - font_px * 1.55).min(32.0);
                    }
                }
                InlineItem::Image {
                    src, width_hint, ..
                } => {
                    has_img = true;
                    extra_h += self.image_card_height(src, *width_hint) + 8.0;
                    if cur_w > 0.0 {
                        lines += 1;
                        cur_w = 0.0;
                    }
                }
            }
        }

        if !has_text && has_img {
            return (0, extra_h, true);
        }
        (lines.max(1), extra_h, has_img)
    }

    /// 按已解析的 `RichBlock` AST 与当前实际栏宽/排版设置精确计算块渲染高度，彻底杜绝多行表格/列表/混合块裁切。
    fn compute_rich_block_height(&self, block: &RichBlock, content_w: f32) -> (f32, bool) {
        let tm = self.settings.typography_metrics();
        let pad_v = (tm.paragraph_gap * 0.5 + 3.0).clamp(2.0, 20.0);
        let node_gap = tm.paragraph_gap.clamp(2.0, 32.0);
        let mut total = pad_v * 2.0 + 6.0;
        let mut has_images = false;
        if block.nodes.len() > 1 {
            total += (block.nodes.len() - 1) as f32 * node_gap;
        }
        let body_sz = tm.body_size();
        let body_lh = tm.body_line_h();
        let (list_sz, list_lh) = tm.list_metrics();
        let (quote_sz, quote_lh) = tm.quote_metrics();
        let (tbl_sz, tbl_lh) = tm.table_metrics();

        for node in &block.nodes {
            match node {
                RichNode::Heading { level, content } => {
                    let (size, line_h) = tm.heading_metrics(*level);
                    let (lines, extra, img) =
                        self.measure_inline_metrics(content, content_w, size, true);
                    has_images |= img;
                    let underline = if *level <= 2 { 8.0 } else { 2.0 };
                    total += lines as f32 * line_h + underline + extra;
                }
                RichNode::Paragraph { content } => {
                    let (lines, extra, img) =
                        self.measure_inline_metrics(content, content_w, body_sz, false);
                    has_images |= img;
                    total += lines as f32 * body_lh + 2.0 + extra;
                }
                RichNode::List { items } => {
                    let mut list_h = (items.len().saturating_sub(1) as f32) * 5.0;
                    for item in items {
                        let indent = f32::from(item.depth) * 18.0 + 28.0;
                        let item_w = (content_w - indent).max(64.0);
                        let (lines, extra, img) =
                            self.measure_inline_metrics(&item.content, item_w, list_sz, false);
                        has_images |= img;
                        let text_h = if lines == 0 && img {
                            0.0
                        } else {
                            (lines as f32 * list_lh).max(list_lh)
                        };
                        list_h += text_h + extra;
                    }
                    total += list_h + 4.0;
                }
                RichNode::Quote { lines } => {
                    let quote_w = (content_w - 33.0).max(64.0);
                    let mut q_h = 16.0 + (lines.len().saturating_sub(1) as f32) * 4.0;
                    for line in lines {
                        let (l_count, extra, img) =
                            self.measure_inline_metrics(line, quote_w, quote_sz, false);
                        has_images |= img;
                        q_h += l_count as f32 * quote_lh + extra;
                    }
                    total += q_h;
                }
                RichNode::Table { headers, rows } => {
                    let col_count = headers
                        .len()
                        .max(rows.iter().map(|r| r.len()).max().unwrap_or(0))
                        .max(1);
                    let cell_w = ((content_w - (col_count + 1) as f32) / col_count as f32 - 20.0)
                        .max(36.0);
                    // 含表格顶部工具栏（28px）+ 1px 底部分割线 + 边框余量（6px）。
                    let mut tbl_h = 35.0f32;
                    let hdr_lh = (tbl_lh - 0.5).max(16.0);
                    if !headers.is_empty() {
                        let mut row_h = (hdr_lh + 12.0).max(30.0);
                        for cell in headers {
                            let (l_count, extra, img) =
                                self.measure_inline_metrics(cell, cell_w, tbl_sz, true);
                            has_images |= img;
                            row_h = row_h.max(l_count as f32 * hdr_lh + 13.0 + extra);
                        }
                        tbl_h += row_h;
                    }
                    for (ri, row) in rows.iter().enumerate() {
                        let mut row_h = (tbl_lh + 11.0).max(29.5);
                        for cell in row {
                            let (l_count, extra, img) =
                                self.measure_inline_metrics(cell, cell_w, tbl_sz, false);
                            has_images |= img;
                            row_h = row_h.max(l_count as f32 * tbl_lh + 12.0 + extra);
                        }
                        if !headers.is_empty() || ri > 0 {
                            tbl_h += 1.0;
                        }
                        tbl_h += row_h;
                    }
                    total += tbl_h;
                }
                RichNode::CodeBlock { code, .. } => {
                    let code_w = (content_w - 26.0).max(80.0);
                    let chars_per_line = ((code_w / 7.4).floor() as usize).max(12);
                    let mut visual_lines = 0usize;
                    for line in code.lines() {
                        visual_lines += line.chars().count().div_ceil(chars_per_line).max(1);
                    }
                    total += (visual_lines.max(1) as f32 * 18.5 + 50.0).clamp(76.0, 4800.0);
                }
                RichNode::DisplayMath { latex } => {
                    let key =
                        typst_engine::formula_key(latex, true, self.last_scale_factor, self.dark);
                    let mh = self
                        .formulas
                        .get(&key)
                        .map(|e| (e.logical_h + 44.0).clamp(84.0, 440.0))
                        .unwrap_or(104.0);
                    total += mh;
                }
                RichNode::Image {
                    src, width_hint, ..
                } => {
                    has_images = true;
                    total += self.image_card_height(src, *width_hint);
                }
                RichNode::Rule => {
                    total += 18.0;
                }
            }
        }

        (total.clamp(28.0, 4800.0), has_images)
    }

    /// 视口级 AST 精确行高自校准：涵盖多行 GFM 表格、嵌套列表、混合节点块、代码块、公式与 0-CLS 图片。
    fn maybe_sync_rich_block_height(
        &mut self,
        ix: usize,
        block: &RichBlock,
        content_w: f32,
    ) -> bool {
        if self.active_block == Some(ix) || self.view_mode == ViewMode::Source {
            return false;
        }
        let (mut target_h, has_images) = self.compute_rich_block_height(block, content_w);
        if self.view_mode == ViewMode::Split {
            let raw = self.doc.edit_text(ix);
            let src_w = (self.last_split_left_w - 66.0).max(80.0);
            let src_lines: usize = raw
                .lines()
                .map(|l| {
                    let mut ascii = 0usize;
                    let mut non_ascii = 0usize;
                    for ch in l.chars() {
                        if ch.is_ascii() {
                            ascii += 1;
                        } else {
                            non_ascii += 1;
                        }
                    }
                    let w = (non_ascii as f32) * 13.0 + (ascii as f32) * 7.5;
                    ((w / (src_w * 0.92).max(36.0)).ceil() as usize).max(1)
                })
                .sum::<usize>()
                .max(1);
            let src_h = (src_lines as f32 * 19.0 + 30.0).clamp(52.0, 4800.0);
            target_h = target_h.max(src_h);
        }
        let current = self
            .item_sizes
            .get(ix)
            .map(|s| s.height.as_f32())
            .unwrap_or(0.0);
        let should_update = if has_images {
            (target_h - current).abs() > 6.0
        } else {
            target_h > current + 3.0 || current > target_h + 32.0
        };
        if should_update {
            if self.view_mode == ViewMode::Live {
                if let Some(slot) = self.base_heights.get_mut(ix) {
                    *slot = target_h;
                }
            }
            self.set_item_height(ix, target_h);
            return true;
        }
        false
    }

    fn set_item_height(&mut self, ix: usize, height: f32) {
        let sizes = Rc::make_mut(&mut self.item_sizes);
        if let Some(slot) = sizes.get_mut(ix) {
            slot.height = px(height);
        }
    }

    /// 局部更新被编辑/插入/删除区间的行高表，避免在 50 万块文档上全表重算。
    fn splice_heights(&mut self, ix: usize, old_count: usize, new_count: usize) {
        let tm = self.settings.typography_metrics();
        let mut new_base = Vec::with_capacity(new_count);
        let mut new_sizes = Vec::with_capacity(new_count);
        for k in 0..new_count {
            let h = self.doc.estimate_single_height_with_metrics(ix + k, tm);
            let disp = self.display_height_for(ix + k, h);
            new_base.push(h);
            new_sizes.push(Size::new(px(0.0), px(disp)));
        }
        let end = (ix + old_count).min(self.base_heights.len());
        self.base_heights.splice(ix..end, new_base);
        let sizes = Rc::make_mut(&mut self.item_sizes);
        let size_end = (ix + old_count).min(sizes.len());
        sizes.splice(ix..size_end, new_sizes);
    }

    /// 获取或解析单块的 RichBlock（按 `(ix, revision)` 走视口级 128 项 LRU 缓存）。
    ///
    /// 对于超过 4096B 硬上限切分出的大围栏代码块续块（不含开头的 ```` ``` ````），
    /// 自动还原为 `RichNode::CodeBlock`，防止大代码块后半段退化为普通正文。
    fn rich_block_for(&mut self, ix: usize) -> Arc<RichBlock> {
        let key = (ix, self.doc.revision);
        if let Some(cached) = self.parsed_cache.get(&key) {
            return cached.clone();
        }
        let text = self.doc.block_text(ix);
        let is_code_chunk = self.doc.code_chunks.get(ix).copied().unwrap_or(false);
        let parsed = if is_code_chunk && !starts_with_fence_marker(&text) {
            let code = strip_trailing_closing_fence(&text);
            Arc::new(RichBlock {
                nodes: vec![RichNode::CodeBlock {
                    lang: "code (续)".to_owned(),
                    code,
                }],
            })
        } else if !is_code_chunk
            && ix > 0
            && self.doc.hard_splits.get(ix - 1).copied().unwrap_or(false)
        {
            let prev_cols = self
                .parsed_cache
                .peek(&(ix - 1, self.doc.revision))
                .and_then(|prev| {
                    prev.nodes.last().and_then(|n| match n {
                        RichNode::Table { headers, rows } => {
                            let c = headers
                                .len()
                                .max(rows.first().map(|r| r.len()).unwrap_or(0));
                            (c > 0).then_some(c)
                        }
                        _ => None,
                    })
                });
            if let Some(cont_tbl) = markdown::parse_headless_table_continuation(&text, prev_cols) {
                Arc::new(cont_tbl)
            } else {
                Arc::new(markdown::parse_rich_block(&text))
            }
        } else {
            Arc::new(markdown::parse_rich_block(&text))
        };
        self.parsed_cache.put(key, parsed.clone());
        parsed
    }

    // ------------------------------------------------------------ 块级编辑与操作

    fn activate_block(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.vertical_goal_x = None;
        self.activate_block_with_cursor(ix, None, window, cx);
    }

    /// 激活指定块并可选将输入光标精准定位到 `cursor_byte`（UTF-8 字节偏移）。
    fn activate_block_with_cursor(
        &mut self,
        ix: usize,
        cursor_byte: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if ix >= self.doc.block_count() {
            return;
        }
        if self.active_block == Some(ix) {
            if let Some(pos) = cursor_byte {
                let text = self.input.read(cx).value().to_string();
                let clamped = formatting::clamp_char_boundary(&text, pos.min(text.len()));
                self.input.update(cx, |state, cx| {
                    state.set_selected_range(clamped..clamped, cx);
                });
            }
            let handle = self.input.read(cx).focus_handle(cx);
            handle.focus(window, cx);
            cx.notify();
            return;
        }
        self.commit_active_block_with_span(None, cx);
        if ix >= self.doc.block_count() {
            return;
        }

        let text = self.doc.edit_text(ix);
        let clamped_cursor =
            cursor_byte.map(|pos| formatting::clamp_char_boundary(&text, pos.min(text.len())));
        self.clear_canvas_selection();

        let active_h = if self.view_mode == ViewMode::Source {
            self.source_editor_and_row_height(ix, &text, self.last_source_content_w)
                .1
        } else {
            let base_h = self.base_heights.get(ix).copied().unwrap_or(38.0);
            let disp_h = self.display_height_for(ix, base_h);
            let lines = text.split('\n').count().max(1);
            ((lines as f32) * 21.0 + 124.0)
                .clamp(172.0, 650.0)
                .max(disp_h.min(650.0))
        };

        let placeholder = if self.view_mode == ViewMode::Source {
            ""
        } else {
            "输入 Markdown 正文、代码块或 $LaTeX$ 公式（Esc 完成，Ctrl+Enter 新建下一段）"
        };

        let init_cursor = clamped_cursor.unwrap_or(text.len());
        let init_text_for_hist = text.clone();
        // 用 `&mut *window` 重借用，避免 `&mut Window` 被闭包移走。
        self.input.update(cx, |state, cx| {
            state.set_placeholder(placeholder, &mut *window, cx);
            state.set_value(text, &mut *window, cx);
            if let Some(pos) = clamped_cursor {
                state.set_selected_range(pos..pos, cx);
            }
        });

        self.active_block = Some(ix);
        self.selected_block = Some(ix);
        self.fence_popup = None;
        self.dismissed_fence_key = None;
        self.reset_active_history(ix, init_text_for_hist, init_cursor);
        self.set_item_height(ix, active_h);

        let handle = self.input.read(cx).focus_handle(cx);
        handle.focus(window, cx);
        cx.notify();
    }

    /// 写回当前激活块并返回 `(原块下标, 写回后块数)`；
    /// 若存在块内多次原子操作，按步骤链逐条压入 `Document::history`，确保跨提交撤销依然每次仅退一步。
    fn commit_active_block_with_span(
        &mut self,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) -> Option<(usize, usize)> {
        self.sync_active_draft_history(cx);
        let ix = self.active_block.take()?;
        let hist = self.active_history.take();
        self.fence_popup = None;
        self.dismissed_fence_key = None;

        let raw_value = self.input.read(cx).value().to_string();
        let raw = self.doc.block_text(ix);
        let body = raw.trim_end_matches(&['\n', '\r'][..]);

        // 未改动快路径：跨块上下方向键游走时零 Rope 写入、零缓存清空、零大纲重扫。
        if raw_value == body {
            let disp_h = if self.view_mode == ViewMode::Source {
                self.source_editor_and_row_height(ix, body, self.last_source_content_w)
                    .1
            } else {
                let h = self.base_heights.get(ix).copied().unwrap_or(38.0);
                self.display_height_for(ix, h)
            };
            self.set_item_height(ix, disp_h);
            self.selected_block = Some(ix.min(self.doc.block_count().saturating_sub(1)));
            if let Some(w) = window {
                self.focus_handle.focus(w, cx);
            }
            cx.notify();
            return Some((ix, 1));
        }

        // 已编辑的独立单行公式块（如 `$$E=mc^2$$`）自动规范化为标准三行源码形式 `"$$\nE=mc^2\n$$"`。
        let value = formatting::normalize_standalone_display_math(&raw_value);
        let separator = &raw[body.len()..];
        let suffix = if separator.is_empty() { "\n\n" } else { separator };
        let new_text = format!("{value}{suffix}");

        // 构造原子步骤写回序列：保留本次编辑会话中每一步（含最终规范化态），供 Ctrl+Z 逐步回退。
        let mut step_payloads: Vec<String> = Vec::new();
        if let Some(h) = hist.filter(|h| h.block_ix == ix && h.cursor_idx > 0) {
            for step in h.steps.iter().skip(1).take(h.cursor_idx) {
                let payload = format!("{}{suffix}", step.text);
                if step_payloads.last().map(|s| s.as_str()) != Some(payload.as_str()) {
                    step_payloads.push(payload);
                }
            }
        }
        if step_payloads.last().map(|s| s.as_str()) != Some(new_text.as_str()) {
            step_payloads.push(new_text.clone());
        }

        let maybe_heading =
            text_may_contain_heading(&raw) || text_may_contain_heading(&new_text);

        let new_blocks = if let Some(edit) = self.doc.replace_block_with_steps(ix, &step_payloads) {
            self.splice_heights(ix, 1, edit.new_blocks);
            self.parsed_cache.clear();
            self.refresh_headings_after_edit(ix, 1, edit.new_blocks, maybe_heading);
            // 若提交后的块包含公式，尝试同步测一次 LRU 命中耗时，实时反馈到顶栏 HUD。
            if let Some(latex) = first_latex_in_text(&new_text) {
                let display = new_text.contains("$$");
                if let Some(hit) = typst_engine::lookup_cached(
                    &latex,
                    display,
                    self.last_scale_factor,
                    self.dark,
                ) {
                    self.last_typst_warm_ms = Some(hit.compile_ms);
                }
            }
            let landed = if edit.new_blocks == 0 {
                ix.saturating_sub(1)
            } else {
                ix + edit.new_blocks - 1
            };
            self.selected_block = Some(landed.min(self.doc.block_count().saturating_sub(1)));
            edit.new_blocks
        } else {
            // 极端兜底：恢复旧高度。
            let h = self.base_heights.get(ix).copied().unwrap_or(38.0);
            let disp_h = self.display_height_for(ix, h);
            self.set_item_height(ix, disp_h);
            1
        };

        if let Some(w) = window {
            self.focus_handle.focus(w, cx);
        }
        cx.notify();
        Some((ix, new_blocks))
    }

    /// 写回当前激活块，保留该块原有的空行分隔符；完成后按需恢复根节点焦点。
    fn commit_active_block(
        &mut self,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) -> Option<usize> {
        self.commit_active_block_with_span(window, cx)
            .map(|(ix, _)| ix)
    }

    /// 仅当目标块临近或越出当前可视窗口边缘时柔和滚动，避免视口内跨块游走产生画面跳动。
    fn ensure_block_visible_for_nav(&mut self, target_ix: usize, moving_down: bool) {
        let v_start = self.visible_window.0.load(Ordering::Relaxed);
        let v_end = self.visible_window.1.load(Ordering::Relaxed);
        if moving_down {
            if target_ix + 2 >= v_end || target_ix < v_start {
                self.scroll_handle
                    .scroll_to_item(target_ix, ScrollStrategy::Bottom);
            }
        } else if target_ix <= v_start + 1 || target_ix >= v_end {
            self.scroll_handle
                .scroll_to_item(target_ix, ScrollStrategy::Top);
        }
    }

    /// 跨块上下方向键游走：
    /// - 仅当光标位于当前块真正的第一视觉行（按 `↑`）或最后视觉行（按 `↓`）时跨块；
    /// - 优先读取 `TextareaState::range_to_bounds` 实际排版坐标以精确支持软折行段落，
    ///   首帧未排版（如长按连发）时回退至 `source_visual_lines` 确定性折行模型；
    /// - IME 组合输入期间或存在选区时一律放行给输入法 / 原生文本框。
    fn try_cross_block_vertical_move(
        &mut self,
        dir: isize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self
            .last_cross_block_nav_at
            .is_some_and(|t| t.elapsed() < Duration::from_millis(10))
        {
            return true;
        }
        let Some(ix) = self.active_block else {
            return false;
        };

        let (avail_w, font_px) = if self.view_mode == ViewMode::Source {
            (self.last_source_content_w, self.source_metrics().0)
        } else {
            ((self.last_preview_content_w - 40.0).max(120.0), 13.5)
        };

        let (at_boundary, col_x, at_row_end, may_split) = {
            let state = self.input.read(cx);
            if state.is_composing() {
                return false;
            }
            let sel = state.selected_range();
            if sel.start != sel.end {
                return false;
            }
            let val = state.value().to_string();
            let len = val.len();
            let cursor = formatting::clamp_char_boundary(&val, sel.start.min(len));
            let vlines = Self::source_visual_lines(&val, avail_w, font_px);
            let row_idx = Self::visual_row_for_cursor(&vlines, cursor);
            let row_end = vlines[row_idx].end;
            let row_at_end = cursor >= row_end;
            let has_blank_split = val.contains("\n\n") || val.contains("\r\n\r\n");

            if let (Some(cb), Some(fb), Some(lb)) = (
                state.range_to_bounds(&(cursor..cursor)),
                state.range_to_bounds(&(0..0)),
                state.range_to_bounds(&(len..len)),
            ) {
                let lh = state
                    .line_height()
                    .map(|p| p.as_f32())
                    .unwrap_or(20.0)
                    .max(10.0);
                let cy = cb.origin.y.as_f32();
                let boundary = if dir < 0 {
                    cy <= fb.origin.y.as_f32() + lh * 0.45
                } else {
                    cy >= lb.origin.y.as_f32() - lh * 0.45
                };
                let cx_px = (cb.origin.x.as_f32() - fb.origin.x.as_f32()).max(0.0);
                (boundary, cx_px, row_at_end, has_blank_split)
            } else {
                let boundary = if dir < 0 {
                    row_idx == 0
                } else {
                    row_idx + 1 >= vlines.len()
                };
                let row_start = vlines[row_idx].start.min(cursor);
                let cx_px = Self::visual_width_of_slice(&val[row_start..cursor], font_px);
                (boundary, cx_px, row_at_end, has_blank_split)
            }
        };

        if !at_boundary {
            return false;
        }
        if dir < 0 && ix == 0 {
            return false;
        }
        if dir > 0 && ix + 1 >= self.doc.block_count() && !may_split {
            return false;
        }

        let goal_x = match self.vertical_goal_x {
            Some((gx, at)) if at_row_end && at.elapsed() < Duration::from_millis(1800) => {
                gx.max(col_x)
            }
            _ => col_x,
        };
        self.vertical_goal_x = Some((goal_x, Instant::now()));

        let Some((committed_ix, new_blocks)) = self.commit_active_block_with_span(None, cx) else {
            return false;
        };
        let count = self.doc.block_count();
        if count == 0 {
            return true;
        }

        let target_ix = if dir < 0 {
            if committed_ix == 0 {
                return false;
            }
            committed_ix - 1
        } else {
            let after = committed_ix + new_blocks;
            if after >= count {
                // 已在文档末块：恢复末块编辑态，不丢焦点。
                let last_ix = count - 1;
                let last_len = self.doc.edit_text(last_ix).len();
                self.activate_block_with_cursor(last_ix, Some(last_len), window, cx);
                self.last_cross_block_nav_at = Some(Instant::now());
                return true;
            }
            after
        };

        let target_text = self.doc.edit_text(target_ix);
        let target_vlines = Self::source_visual_lines(&target_text, avail_w, font_px);
        let target_row = if dir < 0 {
            target_vlines.last().cloned().unwrap_or(0..0)
        } else {
            target_vlines.first().cloned().unwrap_or(0..0)
        };
        let target_byte =
            Self::byte_offset_at_visual_x(&target_text, target_row, goal_x, font_px);

        self.ensure_block_visible_for_nav(target_ix, dir > 0);
        self.activate_block_with_cursor(target_ix, Some(target_byte), window, cx);
        self.last_cross_block_nav_at = Some(Instant::now());
        true
    }

    /// 跨块左右方向键游走：在块首按 `←` 跳至上一块末尾，在块尾按 `→` 跳至下一块开头。
    fn try_cross_block_horizontal_move(
        &mut self,
        dir: isize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.vertical_goal_x = None;
        if self
            .last_cross_block_nav_at
            .is_some_and(|t| t.elapsed() < Duration::from_millis(10))
        {
            return true;
        }
        let Some(ix) = self.active_block else {
            return false;
        };

        let at_edge = {
            let state = self.input.read(cx);
            if state.is_composing() {
                return false;
            }
            let sel = state.selected_range();
            if sel.start != sel.end {
                return false;
            }
            if dir < 0 {
                sel.start == 0 && ix > 0
            } else {
                let val = state.value();
                sel.start == val.len()
                    && (ix + 1 < self.doc.block_count()
                        || val.contains("\n\n")
                        || val.contains("\r\n\r\n"))
            }
        };
        if !at_edge {
            return false;
        }

        let Some((committed_ix, new_blocks)) = self.commit_active_block_with_span(None, cx) else {
            return false;
        };
        let count = self.doc.block_count();
        if count == 0 {
            return true;
        }

        let (target_ix, target_byte) = if dir < 0 {
            let prev = committed_ix.saturating_sub(1);
            (prev, self.doc.edit_text(prev).len())
        } else {
            let after = committed_ix + new_blocks;
            if after >= count {
                let last = count - 1;
                let end = self.doc.edit_text(last).len();
                self.activate_block_with_cursor(last, Some(end), window, cx);
                self.last_cross_block_nav_at = Some(Instant::now());
                return true;
            }
            (after, 0)
        };

        self.ensure_block_visible_for_nav(target_ix, dir > 0);
        self.activate_block_with_cursor(target_ix, Some(target_byte), window, cx);
        self.last_cross_block_nav_at = Some(Instant::now());
        true
    }

    /// 在 `before` 之前（上方）插入新段落块并立即进入编辑态；`Some(0)` 或 `None` 表示插到文档最顶部。
    fn insert_and_edit_before(
        &mut self,
        before: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.clear_canvas_selection();
        let target_ix = if self.active_block.is_some() {
            self.commit_active_block_with_span(None, cx)
                .map(|(ix, _)| ix)
                .or(before)
        } else {
            before
        };
        let after_anchor = match target_ix {
            Some(0) | None => None,
            Some(ix) => Some(ix.saturating_sub(1)),
        };
        let new_ix = self.doc.insert_block_after(after_anchor, "");
        self.splice_heights(new_ix, 0, 1);
        self.parsed_cache.clear();
        self.refresh_headings_after_edit(new_ix, 0, 1, false);
        self.scroll_handle
            .scroll_to_item(new_ix, ScrollStrategy::Center);
        self.activate_block(new_ix, window, cx);
    }

    /// 在 `after` 之后（下方）插入新段落块并立即进入编辑态。
    fn insert_and_edit_after(
        &mut self,
        after: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.clear_canvas_selection();
        let base_anchor = if self.active_block.is_some() {
            self.commit_active_block_with_span(None, cx)
                .map(|(ix, count)| {
                    if count == 0 {
                        ix.saturating_sub(1)
                    } else {
                        ix + count - 1
                    }
                })
                .or(after)
        } else {
            after
        };
        let new_ix = self.doc.insert_block_after(base_anchor, "");
        self.splice_heights(new_ix, 0, 1);
        self.parsed_cache.clear();
        self.refresh_headings_after_edit(new_ix, 0, 1, false);
        self.scroll_handle
            .scroll_to_item(new_ix, ScrollStrategy::Center);
        self.activate_block(new_ix, window, cx);
    }

    /// 删除当前激活块（支持 `Ctrl+Z` 完整撤销）。
    fn delete_active_block(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.clear_canvas_selection();
        self.active_history = None;
        self.fence_popup = None;
        self.dismissed_fence_key = None;
        let Some(ix) = self.active_block.take() else {
            return;
        };
        let maybe_heading = text_may_contain_heading(&self.doc.block_text(ix));
        let before_count = self.doc.block_count();
        if let Some(edit) = self.doc.delete_block(ix) {
            if before_count <= 1 {
                self.splice_heights(0, 1, edit.new_blocks);
            } else {
                self.splice_heights(ix, 1, edit.new_blocks);
            }
            self.parsed_cache.clear();
            let deleted_ix = if before_count <= 1 { 0 } else { ix };
            self.refresh_headings_after_edit(
                deleted_ix,
                1,
                edit.new_blocks,
                maybe_heading || before_count <= 1,
            );
            self.selected_block = Some(ix.min(self.doc.block_count().saturating_sub(1)));
            self.show_toast("已删除段落块（按 Ctrl/Cmd+Z 可撤销）", false);
        }
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    /// 直接点击任务复选框切换 `- [ ]` / `- [x]`，不打断预览流。
    fn toggle_task(&mut self, ix: usize, ordinal: usize, cx: &mut Context<Self>) {
        if self.doc.toggle_task_in_block(ix, ordinal) {
            self.parsed_cache.clear();
            let h = self
                .doc
                .estimate_single_height_with_metrics(ix, self.settings.typography_metrics());
            if let Some(slot) = self.base_heights.get_mut(ix) {
                *slot = h;
            }
            self.set_item_height(ix, h);
            cx.notify();
        }
    }

    /// 历史操作（撤销 / 重做）后刷新派生状态。
    fn refresh_after_history(&mut self, cx: &mut Context<Self>) {
        self.active_block = None;
        self.active_history = None;
        self.fence_popup = None;
        self.dismissed_fence_key = None;
        self.clear_canvas_selection();
        self.parsed_cache.clear();
        self.refresh_headings();
        self.rebuild_all_heights();
        cx.notify();
    }

    // ------------------------------------------------------------ 细粒度单步撤销 / 重做与围栏智能补全

    fn reset_active_history(&mut self, ix: usize, initial_text: String, cursor: usize) {
        self.active_history = Some(ActiveBlockHistory {
            block_ix: ix,
            steps: vec![DraftStep {
                text: initial_text,
                cursor,
                kind: AtomicEditKind::Discrete,
                run_chars: 0,
                at: Instant::now(),
            }],
            cursor_idx: 0,
            edited_fence_line: None,
        });
    }

    /// 显式记入一条不可合并的独立原子操作（粘贴、格式化、围栏自动闭合、代码语言补全等）。
    fn record_active_discrete_step(&mut self, text: String, cursor: usize) {
        let Some(ix) = self.active_block else {
            return;
        };
        let now = Instant::now();
        match self.active_history.as_mut() {
            Some(h) if h.block_ix == ix => {
                if h.steps[h.cursor_idx].text == text {
                    h.steps[h.cursor_idx].cursor = cursor;
                    return;
                }
                h.steps.truncate(h.cursor_idx + 1);
                h.steps.push(DraftStep {
                    text,
                    cursor,
                    kind: AtomicEditKind::Discrete,
                    run_chars: 0,
                    at: now,
                });
                if h.steps.len() > 256 {
                    let excess = h.steps.len() - 256;
                    h.steps.drain(1..=excess);
                }
                h.cursor_idx = h.steps.len() - 1;
            }
            _ => {
                self.reset_active_history(ix, text, cursor);
            }
        }
    }

    /// 增量采样当前激活输入框的实时改动，按词/标点/换行/删除边界拆分为细粒度原子撤销步（IME 组合态跳过）。
    fn sync_active_draft_history(&mut self, cx: &App) {
        let Some(ix) = self.active_block else {
            return;
        };
        let (live_text, cursor, is_composing) = {
            let state = self.input.read(cx);
            (
                state.value().to_string(),
                state.cursor(),
                state.is_composing(),
            )
        };
        if is_composing {
            return;
        }
        let now = Instant::now();
        let needs_init = !matches!(self.active_history.as_ref(), Some(h) if h.block_ix == ix);
        if needs_init {
            let saved = self.doc.edit_text(ix);
            self.reset_active_history(ix, saved, 0);
        }
        let Some(h) = self.active_history.as_mut() else {
            return;
        };
        if h.steps[h.cursor_idx].text == live_text {
            h.steps[h.cursor_idx].cursor = cursor;
            return;
        }

        let prev_text = h.steps[h.cursor_idx].text.clone();
        let (kind, delta_chars) = classify_draft_edit(&prev_text, &live_text);

        // 若此次编辑发生在开头的 ```` ``` ```` 围栏行上，标记行首以便已有闭合代码块也能弹出语言补全。
        let line_start = line_bounds_at(&live_text, cursor).0;
        let line_end = line_bounds_at(&live_text, cursor).1;
        let line_trimmed = live_text[line_start..line_end].trim_start();
        if line_trimmed.starts_with("```") {
            h.edited_fence_line = Some(line_start);
        } else if h.edited_fence_line == Some(line_start) {
            h.edited_fence_line = None;
        }

        let at_tip = h.cursor_idx + 1 == h.steps.len();
        let prev_step = &h.steps[h.cursor_idx];
        let elapsed_ms = now.saturating_duration_since(prev_step.at).as_millis();
        let can_coalesce = at_tip
            && h.cursor_idx > 0
            && match (prev_step.kind, kind) {
                (AtomicEditKind::TypingWord, AtomicEditKind::TypingWord) => {
                    elapsed_ms <= 480 && prev_step.run_chars + delta_chars <= 14
                }
                (AtomicEditKind::Delete, AtomicEditKind::Delete) => {
                    elapsed_ms <= 420 && delta_chars <= 1 && prev_step.run_chars + delta_chars <= 10
                }
                (AtomicEditKind::WhitespaceOrPunct, AtomicEditKind::WhitespaceOrPunct) => {
                    elapsed_ms <= 280 && delta_chars <= 1 && prev_step.run_chars + delta_chars <= 4
                }
                _ => false,
            };

        if can_coalesce {
            let cur = &mut h.steps[h.cursor_idx];
            cur.text = live_text;
            cur.cursor = cursor;
            cur.run_chars += delta_chars;
            cur.at = now;
        } else {
            h.steps.truncate(h.cursor_idx + 1);
            h.steps.push(DraftStep {
                text: live_text,
                cursor,
                kind,
                run_chars: delta_chars,
                at: now,
            });
            if h.steps.len() > 256 {
                let excess = h.steps.len() - 256;
                h.steps.drain(1..=excess);
            }
            h.cursor_idx = h.steps.len() - 1;
        }
    }

    fn active_in_block_undo_steps(&self, cx: &App) -> usize {
        let Some(ix) = self.active_block else {
            return 0;
        };
        let Some(h) = self.active_history.as_ref().filter(|h| h.block_ix == ix) else {
            return 0;
        };
        let extra = usize::from(self.input.read(cx).value().as_ref() != h.steps[h.cursor_idx].text);
        h.cursor_idx + extra
    }

    fn can_undo_any(&self, cx: &App) -> bool {
        self.active_in_block_undo_steps(cx) > 0 || self.doc.history.can_undo()
    }

    fn can_redo_any(&self) -> bool {
        let in_block = self
            .active_block
            .and_then(|ix| self.active_history.as_ref().filter(|h| h.block_ix == ix))
            .is_some_and(|h| h.cursor_idx + 1 < h.steps.len());
        in_block || self.doc.history.can_redo()
    }

    fn total_undo_depth(&self, cx: &App) -> usize {
        self.doc.history.depth() + self.active_in_block_undo_steps(cx)
    }

    /// 统一单步撤销入口（覆盖 `Ctrl/Cmd+Z`、工具栏、编辑菜单，同时打通块内单步与跨块单步）。
    fn perform_undo(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.welcome {
            return false;
        }
        self.sync_active_draft_history(cx);

        // 1) 优先在当前激活块内仅撤销 1 步（保留编辑焦点与精准光标，不退出编辑态）。
        if let Some(ix) = self.active_block {
            if let Some(h) = self.active_history.as_mut().filter(|h| h.block_ix == ix) {
                if h.cursor_idx > 0 {
                    h.cursor_idx -= 1;
                    let target_text = h.steps[h.cursor_idx].text.clone();
                    let target_cursor = formatting::clamp_char_boundary(
                        &target_text,
                        h.steps[h.cursor_idx].cursor.min(target_text.len()),
                    );
                    self.fence_popup = None;
                    self.dismissed_fence_key = None;
                    self.input.update(cx, |state, cx| {
                        state.set_value(target_text.clone(), &mut *window, cx);
                        state.set_selected_range(target_cursor..target_cursor, cx);
                    });
                    self.update_active_row_height_for_text(ix, &target_text);
                    let handle = self.input.read(cx).focus_handle(cx);
                    handle.focus(window, cx);
                    self.show_toast("已撤销上一步操作", false);
                    cx.notify();
                    return true;
                }
            }
            // 当前块已回退到刚进入该块时的初态 -> 提交空改动并平滑衔接撤销文档历史中的上一步。
            self.commit_active_block(None, cx);
        }

        let target_ix = self.doc.history.peek_undo_index();
        if self.doc.undo() {
            self.refresh_after_history(cx);
            if let Some(tix) = target_ix {
                let clamped = tix.min(self.doc.block_count().saturating_sub(1));
                self.selected_block = Some(clamped);
                self.scroll_handle
                    .scroll_to_item(clamped, ScrollStrategy::Center);
                if self.view_mode == ViewMode::Source && self.doc.block_count() > 0 {
                    let end_off = self.doc.edit_text(clamped).len();
                    self.activate_block_with_cursor(clamped, Some(end_off), window, cx);
                }
            }
            self.show_toast("已撤销上一步修改", false);
            cx.notify();
            return true;
        }
        false
    }

    /// 统一单步重做入口（覆盖 `Ctrl/Cmd+Y`、`Ctrl/Cmd+Shift+Z`、工具栏、编辑菜单）。
    fn perform_redo(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.welcome {
            return false;
        }
        self.sync_active_draft_history(cx);

        if let Some(ix) = self.active_block {
            if let Some(h) = self.active_history.as_mut().filter(|h| h.block_ix == ix) {
                if h.cursor_idx + 1 < h.steps.len() {
                    h.cursor_idx += 1;
                    let target_text = h.steps[h.cursor_idx].text.clone();
                    let target_cursor = formatting::clamp_char_boundary(
                        &target_text,
                        h.steps[h.cursor_idx].cursor.min(target_text.len()),
                    );
                    self.fence_popup = None;
                    self.dismissed_fence_key = None;
                    self.input.update(cx, |state, cx| {
                        state.set_value(target_text.clone(), &mut *window, cx);
                        state.set_selected_range(target_cursor..target_cursor, cx);
                    });
                    self.update_active_row_height_for_text(ix, &target_text);
                    let handle = self.input.read(cx).focus_handle(cx);
                    handle.focus(window, cx);
                    self.show_toast("已重做下一步操作", false);
                    cx.notify();
                    return true;
                }
            }
            if self.doc.history.can_redo() {
                self.commit_active_block(None, cx);
            }
        }

        let target_ix = self.doc.history.peek_redo_index();
        if self.doc.redo() {
            self.refresh_after_history(cx);
            if let Some(tix) = target_ix {
                let clamped = tix.min(self.doc.block_count().saturating_sub(1));
                self.selected_block = Some(clamped);
                self.scroll_handle
                    .scroll_to_item(clamped, ScrollStrategy::Center);
                if self.view_mode == ViewMode::Source && self.doc.block_count() > 0 {
                    let end_off = self.doc.edit_text(clamped).len();
                    self.activate_block_with_cursor(clamped, Some(end_off), window, cx);
                }
            }
            self.show_toast("已重做修改", false);
            cx.notify();
            return true;
        }
        false
    }

    fn update_active_row_height_for_text(&mut self, ix: usize, text: &str) {
        let active_h = if self.view_mode == ViewMode::Source {
            self.source_editor_and_row_height(ix, text, self.last_source_content_w)
                .1
        } else {
            let lines = text.split('\n').count().max(1);
            let base_h = self.base_heights.get(ix).copied().unwrap_or(172.0);
            let disp_h = self.display_height_for(ix, base_h);
            ((lines as f32) * 21.0 + 124.0)
                .clamp(172.0, 650.0)
                .max(disp_h.min(650.0))
        };
        self.set_item_height(ix, active_h);
    }

    fn dedup_active_key_intercept(&mut self) -> bool {
        if self
            .last_key_intercept_at
            .is_some_and(|t| t.elapsed() < Duration::from_millis(16))
        {
            return true;
        }
        self.last_key_intercept_at = Some(Instant::now());
        false
    }

    fn try_intercept_active_undo(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.input.read(cx).is_composing() {
            return false;
        }
        if self.dedup_active_key_intercept() {
            return true;
        }
        self.perform_undo(window, cx);
        true
    }

    fn try_intercept_active_redo(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.input.read(cx).is_composing() {
            return false;
        }
        if self.dedup_active_key_intercept() {
            return true;
        }
        self.perform_redo(window, cx);
        true
    }

    /// 实时同步代码块语言自动补全浮层（当光标位于开头的 ```` ``` ```` 或 ```` ```b ```` 行时触发）。
    fn sync_fence_completion_popup(&mut self, cx: &App) {
        let Some(ix) = self.active_block else {
            self.fence_popup = None;
            return;
        };
        if self.settings_open
            || self.help_open
            || self.about_open
            || self.search_open
            || self.pending_action.is_some()
            || self.formula_modal.is_some()
            || self.image_modal.is_some()
        {
            self.fence_popup = None;
            return;
        }

        let (text, sel, composing) = {
            let state = self.input.read(cx);
            (
                state.value().to_string(),
                state.selected_range(),
                state.is_composing(),
            )
        };
        if composing || sel.start != sel.end {
            self.fence_popup = None;
            return;
        }
        let cursor = formatting::clamp_char_boundary(&text, sel.start.min(text.len()));
        let edited_line = self
            .active_history
            .as_ref()
            .filter(|h| h.block_ix == ix)
            .and_then(|h| h.edited_fence_line);

        let Some((line_start, line_end, prefix, is_unclosed)) =
            detect_opening_code_fence_at_cursor(&text, cursor)
        else {
            self.fence_popup = None;
            return;
        };

        // 对已经闭合的既有代码块，仅在用户主动编辑开头围栏行且有非空前缀时弹出，绝不干扰方向键浏览。
        let allow_popup = is_unclosed || (edited_line == Some(line_start) && !prefix.is_empty());
        if !allow_popup {
            self.fence_popup = None;
            return;
        }

        if let Some((d_ix, d_ls, ref d_pref)) = self.dismissed_fence_key {
            if d_ix == ix && d_ls == line_start && d_pref == &prefix {
                self.fence_popup = None;
                return;
            }
        }

        let candidates = syntax::complete_code_languages(&prefix);
        if candidates.is_empty() {
            self.fence_popup = None;
            return;
        }

        let selected_idx = match self.fence_popup.as_ref() {
            Some(prev)
                if prev.block_ix == ix
                    && prev.line_start == line_start
                    && prev.prefix == prefix =>
            {
                prev.selected_idx.min(candidates.len().saturating_sub(1))
            }
            _ => 0,
        };

        self.fence_popup = Some(FenceCompletionPopup {
            block_ix: ix,
            line_start,
            line_end,
            prefix,
            candidates,
            selected_idx,
        });
    }

    fn try_fence_popup_move(&mut self, delta: isize, cx: &mut Context<Self>) -> bool {
        if self.input.read(cx).is_composing() {
            return false;
        }
        self.sync_active_draft_history(cx);
        self.sync_fence_completion_popup(cx);
        let Some((block_ix, line_start, prefix_empty, selected_idx, len)) =
            self.fence_popup.as_ref().map(|p| {
                (
                    p.block_ix,
                    p.line_start,
                    p.prefix.is_empty(),
                    p.selected_idx,
                    p.candidates.len(),
                )
            })
        else {
            return false;
        };
        if len == 0 {
            return false;
        }
        // 仅输入了 ```（前缀为空）且停在首项「纯代码块」时按 ↑，自动收起浮层并放行光标向上移动。
        if delta < 0 && prefix_empty && selected_idx == 0 {
            if let Some(p) = self.fence_popup.take() {
                self.dismissed_fence_key = Some((block_ix, line_start, p.prefix));
            }
            cx.notify();
            return false;
        }
        if self.dedup_active_key_intercept() {
            return true;
        }
        if let Some(popup) = self.fence_popup.as_mut() {
            let n = len as isize;
            popup.selected_idx = ((selected_idx as isize + delta).rem_euclid(n)) as usize;
        }
        cx.notify();
        true
    }

    fn try_dismiss_fence_popup(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(popup) = self.fence_popup.take() else {
            return false;
        };
        self.dismissed_fence_key = Some((popup.block_ix, popup.line_start, popup.prefix));
        self.last_key_intercept_at = Some(Instant::now());
        cx.notify();
        true
    }

    fn confirm_fence_candidate(
        &mut self,
        candidate_idx: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(ix) = self.active_block else {
            return false;
        };
        let Some(popup) = self.fence_popup.clone() else {
            return false;
        };
        let Some(opt) = popup.candidates.get(candidate_idx) else {
            return false;
        };
        self.sync_active_draft_history(cx);
        let text = self.input.read(cx).value().to_string();
        let cursor = self.input.read(cx).cursor();
        let Some((next_text, next_cursor)) =
            compute_auto_close_on_enter(&text, cursor, Some(opt.id))
        else {
            return false;
        };
        self.fence_popup = None;
        self.dismissed_fence_key = None;
        if let Some(h) = self.active_history.as_mut().filter(|h| h.block_ix == ix) {
            h.edited_fence_line = None;
        }
        self.input.update(cx, |state, cx| {
            state.set_value(next_text.clone(), &mut *window, cx);
            state.set_selected_range(next_cursor..next_cursor, cx);
        });
        self.record_active_discrete_step(next_text.clone(), next_cursor);
        self.update_active_row_height_for_text(ix, &next_text);
        let handle = self.input.read(cx).focus_handle(cx);
        handle.focus(window, cx);
        cx.notify();
        true
    }

    fn try_confirm_fence_popup(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.input.read(cx).is_composing() {
            return false;
        }
        let Some(idx) = self.fence_popup.as_ref().map(|p| p.selected_idx) else {
            return false;
        };
        if self.dedup_active_key_intercept() {
            return true;
        }
        self.confirm_fence_candidate(idx, window, cx)
    }

    /// 激活编辑态按 `Enter`：
    /// 1. 若代码块语言补全浮层开启，确定选中语言并自动闭合尾部 ```` ``` ````，光标停在中间空行；
    /// 2. 否则检测当前行是否为未闭合的 ```` ``` ```` / ```` ```lang ```` 或 `"$$"`，自动补全尾部闭合标记并将光标移至中间行。
    fn try_handle_active_enter(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(ix) = self.active_block else {
            return false;
        };
        let (text, sel, composing) = {
            let state = self.input.read(cx);
            (
                state.value().to_string(),
                state.selected_range(),
                state.is_composing(),
            )
        };
        if composing || sel.start != sel.end {
            return false;
        }

        // 先同步草稿与语言补全浮层，杜绝高速连打时的跨帧竞态。
        self.sync_active_draft_history(cx);
        self.sync_fence_completion_popup(cx);

        // 检查是否触发了语言补全浮层或自动闭合
        let override_lang = self
            .fence_popup
            .as_ref()
            .and_then(|p| p.candidates.get(p.selected_idx))
            .map(|o| o.id);

        let Some((next_text, next_cursor)) =
            compute_auto_close_on_enter(&text, sel.start, override_lang)
        else {
            return false;
        };
        if self.dedup_active_key_intercept() {
            return true;
        }

        self.fence_popup = None;
        self.dismissed_fence_key = None;
        if let Some(h) = self.active_history.as_mut().filter(|h| h.block_ix == ix) {
            h.edited_fence_line = None;
        }
        self.input.update(cx, |state, cx| {
            state.set_value(next_text.clone(), &mut *window, cx);
            state.set_selected_range(next_cursor..next_cursor, cx);
        });
        self.record_active_discrete_step(next_text.clone(), next_cursor);
        self.update_active_row_height_for_text(ix, &next_text);
        let handle = self.input.read(cx).focus_handle(cx);
        handle.focus(window, cx);
        cx.notify();
        true
    }

    // ------------------------------------------------------------ 搜索与导航

    fn run_search(&mut self, query: &str) {
        self.last_query = query.to_owned();
        let (hits, total, ms) = self.doc.search_blocks(query, 5_000);
        self.match_set = hits.iter().copied().collect();
        self.matches = hits;
        self.match_total_hits = total;
        self.search_ms = ms;
        self.match_cursor = 0;
        if let Some(&first_block) = self.matches.first() {
            self.selected_block = Some(first_block);
            self.scroll_handle
                .scroll_to_item(first_block, ScrollStrategy::Center);
        }
    }

    fn goto_match(&mut self, delta: isize, cx: &mut Context<Self>) {
        if self.matches.is_empty() {
            return;
        }
        let len = self.matches.len() as isize;
        let next = ((self.match_cursor as isize + delta) % len + len) % len;
        self.match_cursor = next as usize;
        let block = self.matches[self.match_cursor];
        self.selected_block = Some(block);
        self.scroll_handle
            .scroll_to_item(block, ScrollStrategy::Center);
        cx.notify();
    }

    fn close_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.search_open = false;
        self.replace_open = false;
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    fn open_search(&mut self, with_replace: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.open_menu = None;
        if self.welcome {
            return;
        }
        self.search_open = true;
        self.replace_open = with_replace;
        let handle = self.search_input.read(cx).focus_handle(cx);
        handle.focus(window, cx);
        cx.notify();
    }

    fn replace_current_match(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let query = self.search_input.read(cx).value().replace(['\n', '\r'], "");
        let replacement = self.replace_input.read(cx).value().replace(['\n', '\r'], "");
        if query.is_empty() || self.matches.is_empty() {
            return;
        }
        self.commit_active_block(None, cx);
        let target = self.matches[self.match_cursor.min(self.matches.len() - 1)];
        if self.doc.replace_first_in_block(target, &query, &replacement) {
            self.parsed_cache.clear();
            self.refresh_headings();
            self.rebuild_all_heights();
            self.run_search(&query);
            self.show_toast("✓ 已替换当前命中项（Ctrl+Z 可撤销）", false);
        }
        let _ = window;
        cx.notify();
    }

    fn replace_all_matches(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let query = self.search_input.read(cx).value().replace(['\n', '\r'], "");
        let replacement = self.replace_input.read(cx).value().replace(['\n', '\r'], "");
        if query.is_empty() {
            return;
        }
        self.commit_active_block(None, cx);
        let replaced = self.doc.replace_all(&query, &replacement);
        if replaced > 0 {
            self.parsed_cache.clear();
            self.refresh_headings();
            self.rebuild_all_heights();
            self.run_search(&query);
            self.show_toast(
                format!("✓ 已全部替换 {} 处（Ctrl+Z 可逐步撤销）", format_commas(replaced)),
                false,
            );
        } else {
            self.show_toast("未找到可替换的匹配项", false);
        }
        cx.notify();
    }

    fn jump_to_block(&mut self, block: usize, strategy: ScrollStrategy, window: &mut Window, cx: &mut Context<Self>) {
        let count = self.doc.block_count();
        if count == 0 {
            return;
        }
        self.commit_active_block(None, cx);
        let target = block.min(count - 1);
        self.selected_block = Some(target);
        self.scroll_handle.scroll_to_item(target, strategy);
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    // ------------------------------------------------------------ 全局快捷键

    fn handle_shortcut(
        &mut self,
        ev: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = ev.keystroke.key.as_str();
        let m = &ev.keystroke.modifiers;
        let cmd = m.control || m.platform;

        // 1) 浮层与下拉菜单优先响应 Esc。
        if key == "escape" {
            if self.open_menu.is_some() {
                self.open_menu = None;
                self.focus_handle.focus(window, cx);
                cx.notify();
                return;
            }
            if self.formula_modal.is_some() || self.image_modal.is_some() {
                self.formula_modal = None;
                self.image_modal = None;
                self.focus_handle.focus(window, cx);
                cx.notify();
                return;
            }
            if self.settings_open {
                self.close_settings(window, cx);
                return;
            }
            if self.help_open || self.about_open {
                self.help_open = false;
                self.about_open = false;
                self.focus_handle.focus(window, cx);
                cx.notify();
                return;
            }
            if self.pending_action.is_some() {
                self.pending_action = None;
                cx.notify();
                return;
            }
            if self.search_open {
                self.close_search(window, cx);
                return;
            }
            if self.canvas_selection.is_some() {
                self.clear_canvas_selection();
                cx.notify();
                return;
            }
            if self.active_block.is_some() {
                self.commit_active_block(Some(window), cx);
                return;
            }
        }

        // 未保存确认弹窗处于前景时，按 Enter 快速执行「保存并继续 / 保存并退出」。
        if let Some(action) = self.pending_action.clone() {
            if !cmd && !m.alt && !m.shift && key == "enter" {
                if self.save(window, cx) {
                    self.execute_action(action, window, cx);
                }
                return;
            }
        }

        if key == "f1" {
            self.open_menu = None;
            self.about_open = false;
            self.help_open = !self.help_open;
            cx.notify();
            return;
        }

        // Alt + 助记字母快速展开一级菜单（Windows 成熟桌面软件体验）。
        if m.alt && !cmd {
            let menu = match (key, m.shift) {
                ("f", false) => Some(MenuId::File),
                ("e", false) => Some(MenuId::Edit),
                ("p", false) => Some(MenuId::Paragraph),
                ("o", false) => Some(MenuId::Format),
                ("v", false) => Some(MenuId::View),
                ("h", false) => Some(MenuId::Help),
                ("5", true) => {
                    self.apply_inline_action(InlineFormat::Strike, window, cx);
                    return;
                }
                _ => None,
            };
            if let Some(menu_id) = menu {
                self.open_menu = if self.open_menu == Some(menu_id) {
                    None
                } else {
                    Some(menu_id)
                };
                cx.notify();
                return;
            }
        }

        // 2) 组合快捷键（macOS Cmd / Windows+Linux Ctrl）。
        if cmd {
            match (key, m.shift) {
                ("s", false) => {
                    if !self.welcome {
                        self.save(window, cx);
                    }
                }
                ("s", true) => {
                    if !self.welcome {
                        self.save_as(window, cx);
                    }
                }
                ("o", false) => self.request_action(PendingAction::Open, window, cx),
                ("o", true) => self.open_folder_dialog(window, cx),
                ("n", false) => self.request_action(PendingAction::New, window, cx),
                ("n", true) => self.new_window(cx),
                ("p", false) => self.print_document(window, cx),
                ("w", false) => {
                    if !self.welcome {
                        self.request_action(PendingAction::GoWelcome, window, cx);
                    }
                }
                ("q", false) => self.request_action(PendingAction::QuitApp, window, cx),
                ("z", false) => {
                    if !self.welcome {
                        self.perform_undo(window, cx);
                    }
                }
                ("z", true) | ("y", false) => {
                    if !self.welcome {
                        self.perform_redo(window, cx);
                    }
                }
                ("v", false) | ("v", true) if !m.alt => {
                    if !self.help_open
                        && !self.about_open
                        && !self.settings_open
                        && self.formula_modal.is_none()
                        && self.image_modal.is_none()
                    {
                        if self.active_block.is_some() {
                            self.try_intercept_active_paste(window, cx);
                        } else {
                            self.paste_from_clipboard(window, cx);
                        }
                    }
                }
                (",", false) => {
                    if self.settings_open {
                        self.close_settings(window, cx);
                    } else {
                        self.open_settings(window, cx);
                    }
                }
                ("b", false) => self.apply_inline_action(InlineFormat::Bold, window, cx),
                ("b", true) => {
                    if !self.welcome {
                        self.toolbar_open = !self.toolbar_open;
                        cx.notify();
                    }
                }
                ("i", false) => self.apply_inline_action(InlineFormat::Italic, window, cx),
                ("i", true) => self.insert_image_dialog(window, cx),
                ("k", false) => self.apply_inline_action(InlineFormat::Link, window, cx),
                ("k", true) => self.apply_block_action(BlockFormat::CodeBlock, window, cx),
                ("`", false) => self.apply_inline_action(InlineFormat::Code, window, cx),
                ("m", false) => self.apply_inline_action(InlineFormat::Math, window, cx),
                ("m", true) => self.apply_block_action(BlockFormat::MathBlock, window, cx),
                ("q", true) => self.apply_block_action(BlockFormat::Quote, window, cx),
                ("u", true) => self.apply_block_action(BlockFormat::BulletList, window, cx),
                ("7", true) => self.apply_block_action(BlockFormat::OrderedList, window, cx),
                ("x", true) => self.apply_block_action(BlockFormat::TaskList, window, cx),
                ("t", true) => self.apply_block_action(BlockFormat::Table, window, cx),
                ("1", false) => self.apply_block_action(BlockFormat::Heading(1), window, cx),
                ("2", false) => self.apply_block_action(BlockFormat::Heading(2), window, cx),
                ("3", false) => self.apply_block_action(BlockFormat::Heading(3), window, cx),
                ("4", false) => self.apply_block_action(BlockFormat::Heading(4), window, cx),
                ("0", false) => self.apply_block_action(BlockFormat::Paragraph, window, cx),
                ("/", _) => {
                    if !self.welcome {
                        let next = if self.view_mode == ViewMode::Source {
                            ViewMode::Live
                        } else {
                            ViewMode::Source
                        };
                        self.set_view_mode(next, window, cx);
                    }
                }
                ("d", true) => {
                    if !self.welcome {
                        let next = if self.view_mode == ViewMode::Split {
                            ViewMode::Live
                        } else {
                            ViewMode::Split
                        };
                        self.set_view_mode(next, window, cx);
                    }
                }
                ("l", true) => {
                    self.set_dark_mode(!self.dark, cx);
                }
                ("e", true) => {
                    if !self.welcome {
                        self.zen_mode = !self.zen_mode;
                        cx.notify();
                    }
                }
                ("\\", _) => {
                    if !self.welcome {
                        self.zen_mode = false;
                        self.sidebar_open = !self.sidebar_open;
                        cx.notify();
                    }
                }
                ("c", false) => {
                    if !self.welcome
                        && self.active_block.is_none()
                        && !self.search_open
                        && !self.settings_open
                        && self.canvas_selection.is_some()
                    {
                        self.copy_canvas_selection(false, cx);
                    }
                }
                ("c", true) => {
                    if !self.welcome
                        && self.active_block.is_none()
                        && !self.search_open
                        && !self.settings_open
                        && self.canvas_selection.is_some()
                    {
                        self.copy_canvas_selection(true, cx);
                    }
                }
                ("x", false) => {
                    if !self.welcome
                        && self.active_block.is_none()
                        && !self.search_open
                        && !self.settings_open
                        && self.canvas_selection.is_some()
                    {
                        self.copy_canvas_selection(false, cx);
                        self.delete_canvas_selection(window, cx);
                    }
                }
                ("a", false) => {
                    if !self.welcome
                        && self.active_block.is_none()
                        && !self.search_open
                        && !self.settings_open
                        && !self.help_open
                        && !self.about_open
                        && self.formula_modal.is_none()
                        && self.image_modal.is_none()
                    {
                        self.select_all_blocks(window, cx);
                    }
                }
                ("f", _) => self.open_search(false, window, cx),
                ("h", false) => self.open_search(true, window, cx),
                ("enter", true) => {
                    if !self.welcome {
                        let anchor = self.active_block.or(self.selected_block);
                        self.insert_and_edit_before(anchor, window, cx);
                    }
                }
                ("enter", false) => {
                    if !self.welcome {
                        let anchor = self.active_block.or(self.selected_block);
                        self.insert_and_edit_after(anchor, window, cx);
                    }
                }
                ("home", false) => {
                    if !self.welcome && self.active_block.is_none() {
                        self.scroll_canvas_to_ratio(0.0);
                        cx.notify();
                    }
                }
                ("end", false) => {
                    if !self.welcome && self.active_block.is_none() {
                        self.scroll_canvas_to_ratio(1.0);
                        cx.notify();
                    }
                }
                _ => {}
            }
            return;
        }

        // Shift + Insert（Windows / Linux 经典粘贴快捷键）
        if m.shift && !cmd && !m.alt && key == "insert" {
            if !self.help_open
                && !self.about_open
                && self.formula_modal.is_none()
                && self.image_modal.is_none()
            {
                if self.active_block.is_some() {
                    self.try_intercept_active_paste(window, cx);
                } else {
                    self.paste_from_clipboard(window, cx);
                }
            }
            return;
        }

        // 3) 预览态方向键 / 翻页键导航 + Enter 快速编辑。
        if !self.welcome
            && self.active_block.is_none()
            && !self.search_open
            && self.open_menu.is_none()
            && self.formula_modal.is_none()
            && self.image_modal.is_none()
            && !self.help_open
            && !self.about_open
        {
            let count = self.doc.block_count();
            if count == 0 {
                return;
            }
            match key {
                "down" => {
                    let next = self
                        .selected_block
                        .map(|i| (i + 1).min(count - 1))
                        .unwrap_or(0);
                    self.selected_block = Some(next);
                    self.scroll_handle
                        .scroll_to_item(next, ScrollStrategy::Center);
                    cx.notify();
                }
                "up" => {
                    let prev = self
                        .selected_block
                        .map(|i| i.saturating_sub(1))
                        .unwrap_or(0);
                    self.selected_block = Some(prev);
                    self.scroll_handle
                        .scroll_to_item(prev, ScrollStrategy::Center);
                    cx.notify();
                }
                "pagedown" => {
                    let (_, view_h) = self.canvas_viewport_metrics(window);
                    self.scroll_canvas_by_pixels(-(view_h * 0.85));
                    cx.notify();
                }
                "pageup" => {
                    let (_, view_h) = self.canvas_viewport_metrics(window);
                    self.scroll_canvas_by_pixels(view_h * 0.85);
                    cx.notify();
                }
                "home" => {
                    self.scroll_canvas_to_ratio(0.0);
                    cx.notify();
                }
                "end" => {
                    self.scroll_canvas_to_ratio(1.0);
                    cx.notify();
                }
                "enter" => {
                    let target = self.selected_block.unwrap_or(0).min(count - 1);
                    self.activate_block(target, window, cx);
                }
                "backspace" | "delete" => {
                    if self.canvas_selection.is_some() {
                        self.delete_canvas_selection(window, cx);
                    }
                }
                _ => {}
            }
        }
    }

    // ------------------------------------------------------------ 公式异步引擎与 2x 灯箱

    /// 同步查缓存 -> 未命中则按并发上限异步派发到 `background_executor`。
    fn ensure_formula(
        &mut self,
        block_ix: usize,
        latex: String,
        display: bool,
        scale_factor: f32,
        is_dark: bool,
        standalone_display: bool,
        cx: &mut Context<Self>,
    ) {
        if latex.trim().is_empty() {
            return;
        }
        let key = typst_engine::formula_key(&latex, display, scale_factor, is_dark);
        if self.formulas.contains_key(&key)
            || self.formula_errors.contains_key(&key)
            || self.pending.contains(&key)
        {
            return;
        }

        // 1) 同步快路径：直接命中全局 LRU，零占位符闪烁。
        if let Some(hit) = typst_engine::lookup_cached(&latex, display, scale_factor, is_dark) {
            if let Some(entry) = to_formula_entry(&hit, scale_factor, display) {
                self.last_typst_warm_ms = Some(hit.compile_ms);
                self.insert_formula_entry(key, entry.clone());
                if standalone_display {
                    self.maybe_expand_math_block_height(block_ix, entry.logical_h);
                }
                return;
            }
        }

        // 2) 快速拖拽主画布滚动条期间暂停派发新后台公式编译（已缓存公式仍 0ms 同步直出），松手立即补齐。
        if self.is_canvas_scrollbar_dragging() || self.pending.len() >= MAX_IN_FLIGHT_FORMULAS {
            return;
        }
        self.pending.insert(key);

        let executor = cx.background_executor().clone();
        let visible_window = self.visible_window.clone();
        cx.spawn(async move |this, cx| {
            let rendered = executor
                .spawn(async move {
                    // 滚屏代际保护：开编前检查块是否已滚出当前视口太远。
                    let v_start = visible_window.0.load(Ordering::Relaxed);
                    let v_end = visible_window.1.load(Ordering::Relaxed);
                    let near_viewport = block_ix >= v_start.saturating_sub(24)
                        && block_ix <= v_end.saturating_add(24);
                    if !near_viewport {
                        return None;
                    }
                    Some(typst_engine::render_formula(
                        &latex,
                        display,
                        scale_factor,
                        is_dark,
                    ))
                })
                .await;

            this.update(cx, |this, cx| {
                this.pending.remove(&key);
                match rendered {
                    Some(Ok(formula)) => {
                        if formula.cache_hit {
                            this.last_typst_warm_ms = Some(formula.compile_ms);
                        } else {
                            this.last_typst_cold_ms = Some(formula.compile_ms);
                        }
                        if let Some(entry) = to_formula_entry(&formula, scale_factor, display) {
                            let lh = entry.logical_h;
                            this.insert_formula_entry(key, entry);
                            if standalone_display && this.active_block != Some(block_ix) {
                                this.maybe_expand_math_block_height(block_ix, lh);
                            }
                        }
                        cx.notify();
                    }
                    Some(Err(message)) => {
                        this.formula_errors.insert(key, message);
                        cx.notify();
                    }
                    // 已滚出视口被主动跳过：若空出了并发槽位，触发重绘让当前视口公式接棒。
                    None => {
                        cx.notify();
                    }
                }
            })
            .ok();
        })
        .detach();
    }

    fn insert_formula_entry(&mut self, key: u64, entry: FormulaEntry) {
        if self.formulas.len() >= FORMULA_VIEW_CACHE_CAP {
            self.formulas.clear();
        }
        self.formulas.insert(key, entry);
    }

    /// 块级矩阵公式渲染完成后，若实际高度大于估算值，动态调高该块行高避免裁切。
    fn maybe_expand_math_block_height(&mut self, block_ix: usize, logical_h: f32) {
        let needed = (logical_h + 44.0).clamp(84.0, 440.0);
        if let Some(base_h) = self.base_heights.get_mut(block_ix) {
            if needed > *base_h + 4.0 {
                *base_h = needed;
                self.set_item_height(block_ix, needed);
            }
        }
    }

    /// 打开 2x Retina BGRA 公式放大灯箱：按 `scale_factor * 2.0`（即 4x 物理超采样）光栅化。
    fn open_formula_modal(
        &mut self,
        block_ix: usize,
        latex: String,
        scale_factor: f32,
        cx: &mut Context<Self>,
    ) {
        let modal_scale = (scale_factor * 2.0).clamp(2.0, 8.0);
        let is_dark = self.dark;

        // 先尝试同步查缓存，命中则 0 延迟首帧呈现 2x 大图。
        if let Some(hit) = typst_engine::lookup_cached(&latex, true, modal_scale, is_dark) {
            if let Some(entry) = to_modal_formula_entry(&hit, modal_scale) {
                self.last_typst_warm_ms = Some(hit.compile_ms);
                self.formula_modal = Some(FormulaModalState {
                    block_ix,
                    latex,
                    scale_factor,
                    loading: false,
                    entry: Some(entry),
                    error: None,
                    compile_ms: Some(hit.compile_ms),
                    cache_hit: true,
                });
                cx.notify();
                return;
            }
        }

        self.formula_modal = Some(FormulaModalState {
            block_ix,
            latex: latex.clone(),
            scale_factor,
            loading: true,
            entry: None,
            error: None,
            compile_ms: None,
            cache_hit: false,
        });
        cx.notify();

        let executor = cx.background_executor().clone();
        let target_latex = latex.clone();
        cx.spawn(async move |this, cx| {
            let res = executor
                .spawn(async move {
                    typst_engine::render_formula(&latex, true, modal_scale, is_dark)
                })
                .await;

            this.update(cx, |this, cx| {
                let Some(modal) = this.formula_modal.as_mut() else {
                    return;
                };
                if modal.latex != target_latex {
                    return;
                }
                modal.loading = false;
                match res {
                    Ok(formula) => {
                        modal.compile_ms = Some(formula.compile_ms);
                        modal.cache_hit = formula.cache_hit;
                        if formula.cache_hit {
                            this.last_typst_warm_ms = Some(formula.compile_ms);
                        } else {
                            this.last_typst_cold_ms = Some(formula.compile_ms);
                        }
                        modal.entry = to_modal_formula_entry(&formula, modal_scale);
                    }
                    Err(err) => {
                        modal.error = Some(err);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    // ------------------------------------------------------------ 渐进式图片引擎、Lookahead-3 预加载与灯箱

    fn image_column_limits(&self) -> (f32, f32) {
        if self.view_mode == ViewMode::Split {
            (360.0, 420.0)
        } else {
            (COLUMN_WIDTH - 56.0, 560.0)
        }
    }

    fn image_target_px_w(&self, col_max_w: f32, scale_factor: f32) -> u32 {
        ((col_max_w * scale_factor.clamp(1.0, 2.0) * 1.25).round() as u32).clamp(384, 1600)
    }

    fn resolve_image_keys(
        &self,
        raw_src: &str,
        scale_factor: f32,
    ) -> (ImageSource, u64, u64, u32) {
        let source = image_engine::resolve_image_source(
            raw_src,
            self.doc.path(),
            self.workspace_folder.as_deref(),
        );
        let (col_max_w, _) = self.image_column_limits();
        let target_px_w = self.image_target_px_w(col_max_w, scale_factor);
        let mkey = image_engine::meta_key(&source);
        let key = image_engine::image_key(&source, target_px_w);
        (source, mkey, key, target_px_w)
    }

    /// 3 阶段渐进式异步图片调度器：
    /// 1) 同步快路径：优先命中视图 LRU 与 128 MiB 全局缓存（0 延迟零闪烁）；
    /// 2) Stage 0：`< 0.02 ms` 零解码头部探测，立即回写精确宽高比（0-CLS 零跳动）；
    /// 3) Stage 1 -> Stage 2：零拷贝 `mmap` 解码先出 128px 渐进预览，再平滑替换为 `CatmullRom` 高清 BGRA。
    fn ensure_image(
        &mut self,
        block_ix: usize,
        raw_src: &str,
        scale_factor: f32,
        is_prefetch: bool,
        cx: &mut Context<Self>,
    ) {
        let (source, mkey, key, target_px_w) = self.resolve_image_keys(raw_src, scale_factor);

        if let Some(existing) = self.images.peek(&key) {
            if existing.quality == ImageQuality::Full {
                return;
            }
        }
        if self.image_errors.contains_key(&key) || self.pending_images.contains(&key) {
            return;
        }

        // 同步快路径：命中 128 MiB 全局缓存，回滚视口时 0 延迟直出。
        if let Some(hit) = image_engine::lookup_cached(key) {
            if let Some(entry) = to_image_view_entry(&hit) {
                self.image_metas.insert(
                    mkey,
                    ImageMeta {
                        orig_w: hit.orig_w,
                        orig_h: hit.orig_h,
                        file_bytes: hit.file_bytes,
                        format_label: hit.format_label,
                    },
                );
                self.images.put(key, entry);
                let _ = self.sync_image_block_height_by_ix(block_ix);
                return;
            }
        }

        // 同步同步已有头部元数据（零阻塞）。
        if !self.image_metas.contains_key(&mkey) {
            if let Some(Ok(meta)) = image_engine::lookup_meta(mkey) {
                self.image_metas.insert(mkey, meta);
            }
        }

        // 快速拖拽主画布滚动条期间暂停派发新后台图片解码（已缓存图片与头部元数据仍 0ms 同步命中），
        // 彻底避免高速拖曳经过百张截图时打满磁盘与 CPU；松手瞬间立即加载目标视口 + Lookahead-3。
        if self.is_canvas_scrollbar_dragging() {
            return;
        }

        // 并发上限保护：预加载最多占 3 路，当前视口可见图片额外享有 +1 优先通道，永不卡顿主线程。
        let max_conc = if is_prefetch {
            MAX_IN_FLIGHT_IMAGES
        } else {
            MAX_IN_FLIGHT_IMAGES + 1
        };
        if self.pending_images.len() >= max_conc {
            return;
        }
        self.pending_images.insert(key);

        let executor = cx.background_executor().clone();
        let visible_window = self.visible_window.clone();
        let prefetch_horizon = self.prefetch_horizon_block.clone();
        let doc_rev = self.doc.revision;
        let has_meta = self.image_metas.contains_key(&mkey);

        cx.spawn(async move |this, cx| {
            // Stage 0：零解码头部探测，毫秒内锁定真实宽高比。
            if !has_meta {
                let probe_src = source.clone();
                let vw = visible_window.clone();
                let ph = prefetch_horizon.clone();
                let probed = executor
                    .spawn(async move {
                        let v_start = vw.0.load(Ordering::Relaxed);
                        let v_end = vw.1.load(Ordering::Relaxed);
                        let horizon = ph.load(Ordering::Relaxed).max(v_end);
                        let relevant = block_ix >= v_start.saturating_sub(8)
                            && block_ix <= horizon.saturating_add(12);
                        if !relevant {
                            return None;
                        }
                        Some(image_engine::probe_metadata(&probe_src))
                    })
                    .await;

                match probed {
                    None => {
                        this.update(cx, |this, cx| {
                            this.pending_images.remove(&key);
                            cx.notify();
                        })
                        .ok();
                        return;
                    }
                    Some(Err(err)) => {
                        this.update(cx, |this, cx| {
                            this.pending_images.remove(&key);
                            this.image_errors.insert(key, err);
                            if this.doc.revision == doc_rev {
                                let _ = this.sync_image_block_height_by_ix(block_ix);
                            }
                            cx.notify();
                        })
                        .ok();
                        return;
                    }
                    Some(Ok(meta)) => {
                        this.update(cx, |this, cx| {
                            this.image_metas.insert(mkey, meta);
                            if this.doc.revision == doc_rev {
                                let _ = this.sync_image_block_height_by_ix(block_ix);
                            }
                            cx.notify();
                        })
                        .ok();
                    }
                }
            }

            // Stage 1：零拷贝 mmap 解码 + 极速 128px 渐进预览（小图直接一步出高清）。
            let src_stage1 = source.clone();
            let vw1 = visible_window.clone();
            let ph1 = prefetch_horizon.clone();
            let stage1 = executor
                .spawn(async move {
                    let v_start = vw1.0.load(Ordering::Relaxed);
                    let v_end = vw1.1.load(Ordering::Relaxed);
                    let horizon = ph1.load(Ordering::Relaxed).max(v_end);
                    let relevant = block_ix >= v_start.saturating_sub(8)
                        && block_ix <= horizon.saturating_add(12);
                    if !relevant {
                        return None;
                    }
                    Some(image_engine::decode_stage_first(key, &src_stage1, target_px_w))
                })
                .await;

            let inter = match stage1 {
                None => {
                    this.update(cx, |this, cx| {
                        this.pending_images.remove(&key);
                        cx.notify();
                    })
                    .ok();
                    return;
                }
                Some(Err(err)) => {
                    this.update(cx, |this, cx| {
                        this.pending_images.remove(&key);
                        this.image_errors.insert(key, err);
                        if this.doc.revision == doc_rev {
                            let _ = this.sync_image_block_height_by_ix(block_ix);
                        }
                        cx.notify();
                    })
                    .ok();
                    return;
                }
                Some(Ok(inter)) => inter,
            };

            let needs_stage2 = inter.pending_rgba.is_some();
            let stage1_entry = to_image_view_entry(&inter.image);
            let meta = ImageMeta {
                orig_w: inter.orig_w,
                orig_h: inter.orig_h,
                file_bytes: inter.file_bytes,
                format_label: inter.format_label,
            };

            this.update(cx, |this, cx| {
                this.image_metas.insert(mkey, meta);
                if let Some(entry) = stage1_entry {
                    let already_full = this
                        .images
                        .peek(&key)
                        .is_some_and(|e| e.quality == ImageQuality::Full);
                    if !already_full || entry.quality == ImageQuality::Full {
                        this.images.put(key, entry);
                    }
                }
                if this.doc.revision == doc_rev {
                    let _ = this.sync_image_block_height_by_ix(block_ix);
                }
                if !needs_stage2 {
                    this.pending_images.remove(&key);
                }
                cx.notify();
            })
            .ok();

            if !needs_stage2 {
                return;
            }

            // Stage 2：Bicubic CatmullRom 高清 Retina 重采样 + 写入 128 MiB 全局 LRU。
            let vw2 = visible_window.clone();
            let ph2 = prefetch_horizon.clone();
            let stage2 = executor
                .spawn(async move {
                    let v_start = vw2.0.load(Ordering::Relaxed);
                    let v_end = vw2.1.load(Ordering::Relaxed);
                    let horizon = ph2.load(Ordering::Relaxed).max(v_end);
                    let relevant = block_ix >= v_start.saturating_sub(8)
                        && block_ix <= horizon.saturating_add(12);
                    if !relevant {
                        return None;
                    }
                    Some(image_engine::finish_stage_full(key, inter, target_px_w))
                })
                .await;

            this.update(cx, |this, cx| {
                this.pending_images.remove(&key);
                if let Some(full) = stage2 {
                    if let Some(entry) = to_image_view_entry(&full) {
                        this.images.put(key, entry);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Lookahead-3 智能预加载调度器：仅提前预加载当前可视范围后续内的至多 3 张图片，
    /// 用 SIMD 字节预筛跳过非图片块，绝不一次性全量扫描或全量解码整篇文档。
    fn schedule_lookahead_images(
        &mut self,
        after_block: usize,
        scale_factor: f32,
        cx: &mut Context<Self>,
    ) {
        if self.view_mode == ViewMode::Source {
            return;
        }
        let anchor = (after_block, self.doc.revision);
        if self.last_image_prefetch_anchor != Some(anchor) {
            self.last_image_prefetch_anchor = Some(anchor);
            self.lookahead_image_targets.clear();

            let total = self.doc.block_count();
            let scan_end = after_block
                .saturating_add(PREFETCH_SCAN_MAX_BLOCKS)
                .min(total);
            let mut max_found_block = after_block;

            for b_ix in after_block..scan_end {
                if !self.doc.block_may_have_image(b_ix) {
                    continue;
                }
                let block = self.rich_block_for(b_ix);
                let mut found = Vec::new();
                markdown::collect_block_images(&block, &mut found);
                for (src, width_hint) in found {
                    self.lookahead_image_targets
                        .push((b_ix, src.to_owned(), width_hint));
                    max_found_block = b_ix;
                    if self.lookahead_image_targets.len() >= PREFETCH_AHEAD_IMAGES {
                        break;
                    }
                }
                if self.lookahead_image_targets.len() >= PREFETCH_AHEAD_IMAGES {
                    break;
                }
            }
            self.prefetch_horizon_block
                .store(max_found_block, Ordering::Relaxed);
        }

        if self.lookahead_image_targets.is_empty() {
            return;
        }
        let targets = self.lookahead_image_targets.clone();
        for (b_ix, src, _width_hint) in targets {
            if self.pending_images.len() >= MAX_IN_FLIGHT_IMAGES {
                break;
            }
            self.ensure_image(b_ix, &src, scale_factor, true, cx);
        }
    }

    fn sync_image_block_height_by_ix(&mut self, ix: usize) -> bool {
        if ix >= self.doc.block_count()
            || self.active_block == Some(ix)
            || self.view_mode == ViewMode::Source
        {
            return false;
        }
        let block = self.rich_block_for(ix);
        let content_w = self.last_preview_content_w;
        self.maybe_sync_rich_block_height(ix, &block, content_w)
    }

    /// 打开高清 Retina 原图放大灯箱（最高 2400px 宽，按需后台解码）。
    fn open_image_modal(
        &mut self,
        block_ix: usize,
        alt: String,
        raw_src: String,
        cx: &mut Context<Self>,
    ) {
        let source = image_engine::resolve_image_source(
            &raw_src,
            self.doc.path(),
            self.workspace_folder.as_deref(),
        );
        let modal_target_w = 2400u32;
        let key = image_engine::image_key(&source, modal_target_w);

        if let Some(hit) = image_engine::lookup_cached(key) {
            if let Some(entry) = to_image_view_entry(&hit) {
                self.image_modal = Some(ImageModalState {
                    block_ix,
                    alt,
                    raw_src,
                    loading: false,
                    entry: Some(entry),
                    error: None,
                });
                cx.notify();
                return;
            }
        }

        // 先复用当前已加载的视口高清/预览图作为灯箱即时底图，后台无缝升采样到原图 2400px。
        let (_, _, flow_key, _) = self.resolve_image_keys(&raw_src, self.last_scale_factor);
        let preview_fallback = self.images.peek(&flow_key).cloned();
        let target_src = raw_src.clone();

        self.image_modal = Some(ImageModalState {
            block_ix,
            alt,
            raw_src,
            loading: preview_fallback.is_none(),
            entry: preview_fallback,
            error: None,
        });
        cx.notify();

        let executor = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            let res = executor
                .spawn(async move {
                    let inter = image_engine::decode_stage_first(key, &source, modal_target_w)?;
                    Ok::<_, String>(image_engine::finish_stage_full(key, inter, modal_target_w))
                })
                .await;

            this.update(cx, |this, cx| {
                let Some(modal) = this.image_modal.as_mut() else {
                    return;
                };
                if modal.raw_src != target_src {
                    return;
                }
                modal.loading = false;
                match res {
                    Ok(full) => {
                        modal.entry = to_image_view_entry(&full);
                        modal.error = None;
                    }
                    Err(err) => {
                        if modal.entry.is_none() {
                            modal.error = Some(err);
                        }
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn theme(&self) -> Theme {
        if self.dark {
            Theme::dark()
        } else {
            Theme::light()
        }
    }

    // ---------------------------------------------------------------- 欢迎页

    fn welcome_card(
        &self,
        badge: &'static str,
        title: &'static str,
        desc: &'static str,
        primary: bool,
        action: WelcomeAction,
        t: Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let key = match action {
            WelcomeAction::Open => 0usize,
            WelcomeAction::OpenFolder => 1,
            WelcomeAction::New => 2,
            WelcomeAction::Showcase => 3,
            WelcomeAction::Stress => 4,
        };
        let (bg, border, title_fg, desc_fg) = if primary {
            (t.accent, t.accent_bar, 0xFFFF_FFFF, 0xE0E7_FF)
        } else {
            (t.bg_elevated, t.border_subtle, t.text_primary, t.text_muted)
        };

        div()
            .id(("welcome-btn", key))
            .w(px(196.0))
            .p(px(14.0))
            .flex()
            .flex_col()
            .gap(px(5.0))
            .rounded(px(10.0))
            .border_1()
            .border_color(rgb(border))
            .bg(rgb(bg))
            .cursor_pointer()
            .hover(move |s| {
                if primary {
                    s.bg(rgb(t.accent_bar))
                } else {
                    s.bg(rgb(t.bg_hover))
                }
            })
            .on_click(cx.listener(move |this, _ev: &ClickEvent, window, cx| match action {
                WelcomeAction::Open => this.open_dialog_now(window, cx),
                WelcomeAction::OpenFolder => this.open_folder_dialog(window, cx),
                WelcomeAction::New => this.new_document_now(window, cx),
                WelcomeAction::Showcase => this.load_showcase_now(window, cx),
                WelcomeAction::Stress => this.load_stress_now(window, cx),
            }))
            .child(
                div()
                    .text_size(px(10.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(if primary { 0xE0E7_FF } else { t.accent_bar }))
                    .child(badge),
            )
            .child(
                div()
                    .text_size(px(13.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(title_fg))
                    .child(title),
            )
            .child(
                div()
                    .text_size(px(11.0))
                    .text_color(rgb(desc_fg))
                    .child(desc),
            )
    }

    fn welcome_view(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme();
        let mut root = div()
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(t.bg_canvas))
            // 顶部统一桌面菜单栏（启动即支持「文件(F)」完整操作）
            .child(self.menubar_header(cx))
            .child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)));
        if let Some(banner) = self.update_prompt_banner(cx) {
            root = root
                .child(banner)
                .child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)));
        }
        // 主视觉启动台
        root.child(
                div()
                    .flex_1()
                    .w_full()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap(px(10.0))
                    .px(px(24.0))
                    .child(
                        img(self.app_icon.clone())
                            .w(px(84.0))
                            .h(px(84.0))
                            .rounded(px(18.0)),
                    )
                    .child(
                        div()
                            .mt(px(6.0))
                            .text_size(px(30.0))
                            .font_weight(FontWeight::BOLD)
                            .text_color(rgb(t.text_primary))
                            .child("Velo-MD"),
                    )
                    .child(
                        div()
                            .text_size(px(13.5))
                            .text_color(rgb(t.text_secondary))
                            .child("Rust构建的高性能流式Markdown创作工作台"),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .gap(px(8.0))
                            .mt(px(2.0))
                            .child(pill_badge("50MB 秒开 < 100ms", t.emerald, t.emerald_soft_bg))
                            .child(pill_badge("120Hz 虚拟滚动", t.accent_bar, t.accent_soft_bg))
                            .child(pill_badge("BGRA8 2x Typst 公式", t.amber, t.amber_soft_bg)),
                    )
                    .child(
                        div()
                            .mt(px(22.0))
                            .flex()
                            .flex_row()
                            .flex_wrap()
                            .justify_center()
                            .gap(px(12.0))
                            .child(self.welcome_card(
                                "CTRL+O",
                                "打开 Markdown 文稿",
                                "零拷贝 mmap 加载本地 .md / .txt",
                                true,
                                WelcomeAction::Open,
                                t,
                                cx,
                            ))
                            .child(self.welcome_card(
                                "CTRL+SHIFT+O",
                                "打开工作区文件夹",
                                "在左侧文件树浏览并切换多篇文稿",
                                false,
                                WelcomeAction::OpenFolder,
                                t,
                                cx,
                            ))
                            .child(self.welcome_card(
                                "CTRL+N",
                                "新建空白文稿",
                                "立即聚焦编辑块，支持实时公式",
                                false,
                                WelcomeAction::New,
                                t,
                                cx,
                            ))
                            .child(self.welcome_card(
                                "SHOWCASE",
                                "打开交互演示文稿",
                                "体验表格、任务框、分栏与 2x 公式",
                                false,
                                WelcomeAction::Showcase,
                                t,
                                cx,
                            ))
                            .child(self.welcome_card(
                                "BENCHMARK",
                                "50MB 极限压测",
                                "生成 50 万段 + 5000 矩阵 + 5MB Base64",
                                false,
                                WelcomeAction::Stress,
                                t,
                                cx,
                            )),
                    )
                    .child(
                        div()
                            .mt(px(24.0))
                            .px(px(16.0))
                            .py(px(10.0))
                            .rounded(px(8.0))
                            .border_1()
                            .border_color(rgb(t.border_hairline))
                            .bg(rgb(t.bg_elevated))
                            .flex()
                            .flex_row()
                            .flex_wrap()
                            .justify_center()
                            .gap(px(16.0))
                            .text_size(px(11.0))
                            .text_color(rgb(t.text_muted))
                            .child("Alt+F → 文件菜单")
                            .child("单击段落 → 源码卡片")
                            .child("Ctrl+Shift+D → 分栏对照")
                            .child("双击公式 → 2x Retina 放大")
                            .child("Ctrl+P → 印刷级打印/PDF")
                            .child("Ctrl+H → 查找与替换"),
                    ),
            )
    }

    // ---------------------------------------------------------------- 一级菜单栏、模式胶囊与 HUD

    fn top_menu_trigger(
        &self,
        menu: MenuId,
        label: &'static str,
        idx: usize,
        t: Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let is_open = self.open_menu == Some(menu);
        div()
            .id(("top-menu", idx))
            .w(px(58.0))
            .h(px(26.0))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(5.0))
            .bg(rgb(if is_open { t.accent_soft_bg } else { t.bg_frame }))
            .text_size(px(12.0))
            .font_weight(if is_open {
                FontWeight::SEMIBOLD
            } else {
                FontWeight::NORMAL
            })
            .text_color(rgb(if is_open {
                t.accent_bar
            } else {
                t.text_primary
            }))
            .cursor_pointer()
            .hover(move |s| {
                s.bg(rgb(if is_open {
                    t.accent_soft_bg
                } else {
                    t.bg_hover
                }))
            })
            .on_hover(cx.listener(move |this, hovered: &bool, _window, cx| {
                if *hovered && this.open_menu.is_some() && this.open_menu != Some(menu) {
                    this.open_menu = Some(menu);
                    cx.notify();
                }
            }))
            .on_click(cx.listener(move |this, _ev: &ClickEvent, _window, cx| {
                cx.stop_propagation();
                this.open_menu = if this.open_menu == Some(menu) {
                    None
                } else {
                    Some(menu)
                };
                cx.notify();
            }))
            .child(label)
    }

    fn mode_segment_btn(
        &self,
        mode: ViewMode,
        idx: usize,
        hint: &'static str,
        icon_el: AnyElement,
        t: Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let active = self.view_mode == mode;
        div()
            .id(("mode-seg", idx))
            .w(px(30.0))
            .h(px(22.0))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(5.0))
            .bg(rgb(if active {
                t.accent_soft_bg
            } else {
                t.bg_frame
            }))
            .text_color(rgb(if active {
                t.accent_bar
            } else {
                t.text_secondary
            }))
            .cursor_pointer()
            .hover(move |s| {
                s.bg(rgb(if active {
                    t.accent_soft_bg
                } else {
                    t.bg_hover
                }))
            })
            .on_hover(cx.listener(move |this, hovered: &bool, _window, cx| {
                if *hovered {
                    this.hovered_hint = Some(hint);
                    cx.notify();
                } else if this.hovered_hint == Some(hint) {
                    this.hovered_hint = None;
                    cx.notify();
                }
            }))
            .on_click(cx.listener(move |this, _ev: &ClickEvent, window, cx| {
                this.set_view_mode(mode, window, cx);
            }))
            .child(icon_el)
    }

    fn telemetry_hud(&self, t: Theme) -> impl IntoElement {
        let open_ms = self.doc.stats.total_ms;
        let p99 = self.frame_p99_ms();
        let p99_ok = p99 < 4.5;
        let typst_text = match (self.last_typst_cold_ms, self.last_typst_warm_ms) {
            (Some(c), Some(w)) => format!("{c:.1}ms/{w:.2}ms"),
            (Some(c), None) => format!("{c:.1}ms"),
            (None, Some(w)) => format!("LRU {w:.2}ms"),
            (None, None) => "Ready".to_owned(),
        };

        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .h(px(24.0))
            .px(px(9.0))
            .rounded(px(12.0))
            .border_1()
            .border_color(rgb(t.border_hairline))
            .bg(rgb(t.bg_canvas))
            .child(
                div()
                    .w(px(6.0))
                    .h(px(6.0))
                    .rounded(px(3.0))
                    .bg(rgb(t.emerald)),
            )
            .child(
                div()
                    .text_size(px(10.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(t.emerald))
                    .child(format!("{open_ms:.1}ms")),
            )
            .child(div().w(px(1.0)).h(px(10.0)).bg(rgb(t.border_subtle)))
            .child(
                div()
                    .text_size(px(10.0))
                    .text_color(rgb(t.text_muted))
                    .child("p99"),
            )
            .child(
                div()
                    .text_size(px(10.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(if p99_ok { t.text_primary } else { t.amber }))
                    .child(format!("{p99:.2}ms")),
            )
            .child(
                div()
                    .px(px(4.0))
                    .py(px(0.5))
                    .rounded(px(3.5))
                    .bg(rgb(if p99_ok {
                        t.emerald_soft_bg
                    } else {
                        t.amber_soft_bg
                    }))
                    .text_size(px(9.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(if p99_ok { t.emerald } else { t.amber }))
                    .child("120Hz"),
            )
            .child(div().w(px(1.0)).h(px(10.0)).bg(rgb(t.border_subtle)))
            .child(
                div()
                    .text_size(px(10.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(t.accent_bar))
                    .child(typst_text),
            )
    }

    fn menubar_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme();
        let file_name = self
            .doc
            .path()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            .map(str::to_owned)
            .or_else(|| self.suggested_save_name.clone())
            .unwrap_or_else(|| "未命名文稿.md".to_owned());
        let workspace_prefix = self
            .workspace_folder
            .as_ref()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            .map(|w| format!("[{w}] "))
            .unwrap_or_default();
        let doc_title = format!("{workspace_prefix}{file_name}");

        let mut bar = div()
            .h(px(MENUBAR_HEIGHT))
            .w_full()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .px(px(10.0))
            .bg(rgb(t.bg_frame));

        if !self.welcome {
            let sb_icon = if self.sidebar_open && !self.zen_mode {
                IconName::PanelLeftClose
            } else {
                IconName::PanelLeftOpen
            };
            bar = bar.child(
                div()
                    .id("sidebar-toggle")
                    .h(px(26.0))
                    .w(px(26.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(5.0))
                    .text_color(rgb(t.text_secondary))
                    .cursor_pointer()
                    .hover(move |s| s.bg(rgb(t.bg_hover)))
                    .on_hover(cx.listener(|this, hovered: &bool, _window, cx| {
                        this.hovered_hint = if *hovered {
                            Some("切换左侧边栏 (Ctrl+\\)")
                        } else {
                            None
                        };
                        cx.notify();
                    }))
                    .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                        this.open_menu = None;
                        this.zen_mode = false;
                        this.sidebar_open = !this.sidebar_open;
                        cx.notify();
                    }))
                    .child(Icon::new(sb_icon).small().text_color(rgb(t.text_secondary))),
            );
        }

        // 标准桌面一级菜单栏（顶部菜单栏左侧不重复显示 Logo 与软件名，直接从「文件(F)」开始）
        bar = bar.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(2.0))
                .child(self.top_menu_trigger(MenuId::File, "文件(F)", 0, t, cx))
                .child(self.top_menu_trigger(MenuId::Edit, "编辑(E)", 1, t, cx))
                .child(self.top_menu_trigger(MenuId::Paragraph, "段落(P)", 2, t, cx))
                .child(self.top_menu_trigger(MenuId::Format, "格式(O)", 3, t, cx))
                .child(self.top_menu_trigger(MenuId::View, "视图(V)", 4, t, cx))
                .child(self.top_menu_trigger(MenuId::Help, "帮助(H)", 5, t, cx)),
        );

        if !self.welcome {
            let src_color = if self.view_mode == ViewMode::Source {
                t.accent_bar
            } else {
                t.text_secondary
            };
            let split_color = if self.view_mode == ViewMode::Split {
                t.accent_bar
            } else {
                t.text_secondary
            };
            let live_color = if self.view_mode == ViewMode::Live {
                t.accent_bar
            } else {
                t.text_secondary
            };

            bar = bar
                .child(div().w(px(1.0)).h(px(16.0)).mx(px(4.0)).bg(rgb(t.border_subtle)))
                // 参考截图的三态模式切换胶囊：[ ✎ 源码 | ◫ 分栏 | 👁 视图 ]
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(2.0))
                        .p(px(2.0))
                        .rounded(px(7.0))
                        .border_1()
                        .border_color(rgb(t.border_subtle))
                        .bg(rgb(t.bg_canvas))
                        .child(self.mode_segment_btn(
                            ViewMode::Source,
                            0,
                            "纯源码模式 (Ctrl+/)",
                            icon_pencil(src_color),
                            t,
                            cx,
                        ))
                        .child(self.mode_segment_btn(
                            ViewMode::Split,
                            1,
                            "分栏对照模式：左源码 / 右实时预览 (Ctrl+Shift+D)",
                            icon_split_pane(split_color),
                            t,
                            cx,
                        ))
                        .child(self.mode_segment_btn(
                            ViewMode::Live,
                            2,
                            "流式视图模式：所见即所得，点击段落切源码",
                            Icon::new(IconName::Eye)
                                .small()
                                .text_color(rgb(live_color))
                                .into_any_element(),
                            t,
                            cx,
                        )),
                )
                // 参考截图顶部快捷图标：+  ?  🔍
                .child(
                    div()
                        .id("hdr-new-doc")
                        .w(px(26.0))
                        .h(px(26.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(px(5.0))
                        .cursor_pointer()
                        .hover(move |s| s.bg(rgb(t.bg_hover)))
                        .on_hover(cx.listener(|this, hovered: &bool, _window, cx| {
                            this.hovered_hint = if *hovered {
                                Some("新建空白文稿 (Ctrl+N)")
                            } else {
                                None
                            };
                            cx.notify();
                        }))
                        .on_click(cx.listener(|this, _ev: &ClickEvent, window, cx| {
                            this.request_action(PendingAction::New, window, cx);
                        }))
                        .child(Icon::new(IconName::Plus).small().text_color(rgb(t.text_secondary))),
                )
                .child(
                    div()
                        .id("hdr-help")
                        .w(px(26.0))
                        .h(px(26.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(px(5.0))
                        .bg(rgb(if self.help_open {
                            t.accent_soft_bg
                        } else {
                            t.bg_frame
                        }))
                        .text_size(px(13.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(if self.help_open {
                            t.accent_bar
                        } else {
                            t.text_secondary
                        }))
                        .cursor_pointer()
                        .hover(move |s| s.bg(rgb(t.bg_hover)))
                        .on_hover(cx.listener(|this, hovered: &bool, _window, cx| {
                            this.hovered_hint = if *hovered {
                                Some("快捷键与交互指南 (F1)")
                            } else {
                                None
                            };
                            cx.notify();
                        }))
                        .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                            this.open_menu = None;
                            this.about_open = false;
                            this.help_open = !this.help_open;
                            cx.notify();
                        }))
                        .child("?"),
                )
                .child(
                    div()
                        .id("hdr-search")
                        .w(px(26.0))
                        .h(px(26.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(px(5.0))
                        .bg(rgb(if self.search_open {
                            t.accent_soft_bg
                        } else {
                            t.bg_frame
                        }))
                        .cursor_pointer()
                        .hover(move |s| s.bg(rgb(t.bg_hover)))
                        .on_hover(cx.listener(|this, hovered: &bool, _window, cx| {
                            this.hovered_hint = if *hovered {
                                Some("全文搜索 (Ctrl+F) / 替换 (Ctrl+H)")
                            } else {
                                None
                            };
                            cx.notify();
                        }))
                        .on_click(cx.listener(|this, _ev: &ClickEvent, window, cx| {
                            if this.search_open {
                                this.close_search(window, cx);
                            } else {
                                this.open_search(false, window, cx);
                            }
                        }))
                        .child(
                            Icon::new(IconName::Search).small().text_color(rgb(
                                if self.search_open {
                                    t.accent_bar
                                } else {
                                    t.text_secondary
                                },
                            )),
                        ),
                );
        }

        bar = bar.child(div().flex_1());

        if !self.welcome {
            // 右侧文档标题（对齐参考截图右侧 [Product] Title 风格）
            bar = bar
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .child(
                            div()
                                .text_size(px(12.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(t.text_primary))
                                .child(truncate(&doc_title, 26)),
                        )
                        .child(if self.has_unsaved_changes(cx) {
                            div()
                                .px(px(5.0))
                                .py(px(1.0))
                                .rounded(px(4.0))
                                .bg(rgb(t.amber_soft_bg))
                                .text_size(px(9.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(t.amber))
                                .child("● 未保存")
                        } else {
                            div()
                        }),
                )
                .child(if self.zen_mode {
                    div().into_any_element()
                } else {
                    self.telemetry_hud(t).into_any_element()
                });
        }

        // 若检测到已校验的新版本，在顶栏右侧展示轻量可点击更新徽标
        if let Some(ver) = self.update_state.available_version() {
            let ver_label = format!("↑ v{ver}");
            bar = bar.child(
                div()
                    .id("hdr-update-pill")
                    .h(px(24.0))
                    .px(px(8.0))
                    .flex()
                    .items_center()
                    .gap(px(4.0))
                    .rounded(px(999.0))
                    .border_1()
                    .border_color(rgb(t.emerald))
                    .bg(rgb(t.emerald_soft_bg))
                    .text_size(px(10.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(t.emerald))
                    .cursor_pointer()
                    .on_hover(cx.listener(|this, hovered: &bool, _window, cx| {
                        this.hovered_hint = if *hovered {
                            Some("发现已校验新版本：点击打开「关于」安全更新")
                        } else {
                            None
                        };
                        cx.notify();
                    }))
                    .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                        this.open_menu = None;
                        this.help_open = false;
                        this.settings_open = false;
                        this.about_open = true;
                        this.update_banner_visible = false;
                        cx.notify();
                    }))
                    .child(ver_label),
            );
        }

        // 设置与主题一键切换
        let theme_icon = if self.dark {
            IconName::Sun
        } else {
            IconName::Moon
        };
        let settings_active = self.settings_open;
        bar.child(
            div()
                .id("hdr-settings")
                .h(px(26.0))
                .w(px(26.0))
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(5.0))
                .border_1()
                .border_color(rgb(if settings_active {
                    t.accent
                } else {
                    t.border_hairline
                }))
                .bg(rgb(if settings_active {
                    t.accent_soft_bg
                } else {
                    t.bg_elevated
                }))
                .cursor_pointer()
                .hover(move |s| s.bg(rgb(t.bg_hover)))
                .on_hover(cx.listener(|this, hovered: &bool, _window, cx| {
                    this.hovered_hint = if *hovered {
                        Some("设置：字体排版 / 临时目录 / 图床 (Ctrl+,)")
                    } else {
                        None
                    };
                    cx.notify();
                }))
                .on_click(cx.listener(|this, _ev: &ClickEvent, window, cx| {
                    if this.settings_open {
                        this.close_settings(window, cx);
                    } else {
                        this.open_settings(window, cx);
                    }
                }))
                .child(icon_settings_sliders(if settings_active {
                    t.accent_bar
                } else {
                    t.text_secondary
                })),
        )
        .child(
            div()
                .id("theme-toggle")
                .h(px(26.0))
                .w(px(26.0))
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(5.0))
                .border_1()
                .border_color(rgb(t.border_hairline))
                .bg(rgb(t.bg_elevated))
                .cursor_pointer()
                .hover(move |s| s.bg(rgb(t.bg_hover)))
                .on_hover(cx.listener(|this, hovered: &bool, _window, cx| {
                    this.hovered_hint = if *hovered {
                        Some("切换暗黑极客 / 暖白纸感主题 (Ctrl+Shift+L)")
                    } else {
                        None
                    };
                    cx.notify();
                }))
                .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                    this.open_menu = None;
                    this.set_dark_mode(!this.dark, cx);
                }))
                .child(Icon::new(theme_icon).small().text_color(rgb(t.text_secondary))),
        )
    }

    // ---------------------------------------------------------------- 下拉菜单浮层

    fn menu_item_row(
        &self,
        id_key: usize,
        label: String,
        shortcut: &'static str,
        checked: bool,
        disabled: bool,
        t: Theme,
        on_trigger: impl Fn(&mut Self, &ClickEvent, &mut Window, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let fg = if disabled {
            t.text_muted
        } else {
            t.text_primary
        };
        let mut row = div()
            .id(("menu-item", id_key))
            .w_full()
            .h(px(28.0))
            .px(px(10.0))
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(16.0))
            .rounded(px(5.0));

        if !disabled {
            row = row
                .cursor_pointer()
                .hover(move |s| s.bg(rgb(t.accent_soft_bg)))
                .on_click(cx.listener(move |this, ev, window, cx| {
                    cx.stop_propagation();
                    this.open_menu = None;
                    on_trigger(this, ev, window, cx);
                }));
        }

        row.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(7.0))
                .child(
                    div()
                        .w(px(14.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(if checked {
                            Icon::new(IconName::Check)
                                .xsmall()
                                .text_color(rgb(t.accent_bar))
                                .into_any_element()
                        } else {
                            div().into_any_element()
                        }),
                )
                .child(
                    div()
                        .text_size(px(12.0))
                        .text_color(rgb(fg))
                        .child(label),
                ),
        )
        .child(
            div()
                .text_size(px(10.5))
                .text_color(rgb(t.text_muted))
                .child(shortcut),
        )
        .into_any_element()
    }

    fn menu_sep(&self, t: Theme) -> AnyElement {
        div()
            .w_full()
            .py(px(4.0))
            .px(px(8.0))
            .child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)))
            .into_any_element()
    }

    fn menu_section_header(&self, title: &'static str, t: Theme) -> AnyElement {
        div()
            .w_full()
            .px(px(12.0))
            .pt(px(4.0))
            .pb(px(2.0))
            .text_size(px(9.5))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(rgb(t.text_muted))
            .child(title)
            .into_any_element()
    }

    fn menu_dropdown_overlay(&self, menu: MenuId, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme();
        let base_x = if self.welcome { 10.0 } else { 42.0 };
        let panel_left = base_x
            + match menu {
                MenuId::File => 0.0,
                MenuId::Edit => 60.0,
                MenuId::Paragraph => 120.0,
                MenuId::Format => 180.0,
                MenuId::View => 240.0,
                MenuId::Help => 300.0,
            };
        let no_doc = self.welcome;

        let mut panel = div()
            .id("menu-dropdown-card")
            .min_w(px(262.0))
            .max_w(px(320.0))
            .p(px(5.0))
            .rounded(px(8.0))
            .border_1()
            .border_color(rgb(t.border_subtle))
            .bg(rgb(t.bg_elevated))
            .flex()
            .flex_col()
            .on_click(cx.listener(|_this, _ev: &ClickEvent, _window, cx| {
                cx.stop_propagation();
            }));

        match menu {
            MenuId::File => {
                panel = panel
                    .child(self.menu_item_row(
                        101,
                        "新建文稿".to_owned(),
                        "Ctrl+N",
                        false,
                        false,
                        t,
                        |this, _, window, cx| this.request_action(PendingAction::New, window, cx),
                        cx,
                    ))
                    .child(self.menu_item_row(
                        102,
                        "新建窗口".to_owned(),
                        "Ctrl+Shift+N",
                        false,
                        false,
                        t,
                        |this, _, _window, cx| this.new_window(cx),
                        cx,
                    ))
                    .child(self.menu_sep(t))
                    .child(self.menu_item_row(
                        103,
                        "打开...".to_owned(),
                        "Ctrl+O",
                        false,
                        false,
                        t,
                        |this, _, window, cx| this.request_action(PendingAction::Open, window, cx),
                        cx,
                    ))
                    .child(self.menu_item_row(
                        104,
                        "打开文件夹...".to_owned(),
                        "Ctrl+Shift+O",
                        false,
                        false,
                        t,
                        |this, _, window, cx| this.open_folder_dialog(window, cx),
                        cx,
                    ));

                if !self.recent_files.is_empty() {
                    panel = panel.child(self.menu_section_header("最近打开", t));
                    for (ri, path) in self.recent_files.iter().take(5).enumerate() {
                        let name = path
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or("文档")
                            .to_owned();
                        let target = path.clone();
                        panel = panel.child(self.menu_item_row(
                            140 + ri,
                            format!("▸ {}", truncate(&name, 22)),
                            "",
                            false,
                            false,
                            t,
                            move |this, _, window, cx| {
                                this.request_action(
                                    PendingAction::OpenPath(target.clone()),
                                    window,
                                    cx,
                                );
                            },
                            cx,
                        ));
                    }
                    panel = panel.child(self.menu_item_row(
                        149,
                        "清空最近打开记录".to_owned(),
                        "",
                        false,
                        false,
                        t,
                        |this, _, _window, cx| {
                            file_io::clear_recent_files(&mut this.recent_files);
                            this.show_toast("已清空最近打开记录", false);
                            cx.notify();
                        },
                        cx,
                    ));
                }

                panel = panel
                    .child(self.menu_sep(t))
                    .child(self.menu_item_row(
                        105,
                        "保存".to_owned(),
                        "Ctrl+S",
                        false,
                        no_doc,
                        t,
                        |this, _, window, cx| {
                            let _ = this.save(window, cx);
                        },
                        cx,
                    ))
                    .child(self.menu_item_row(
                        106,
                        "另存为...".to_owned(),
                        "Ctrl+Shift+S",
                        false,
                        no_doc,
                        t,
                        |this, _, window, cx| {
                            let _ = this.save_as(window, cx);
                        },
                        cx,
                    ))
                    .child(self.menu_sep(t))
                    .child(self.menu_item_row(
                        107,
                        "导入 (HTML / CSV / LaTeX / 代码)...".to_owned(),
                        "",
                        false,
                        false,
                        t,
                        |this, _, window, cx| {
                            this.request_action(PendingAction::Import, window, cx);
                        },
                        cx,
                    ))
                    .child(self.menu_section_header("导出", t))
                    .child(self.menu_item_row(
                        108,
                        "导出为 HTML (.html)...".to_owned(),
                        "",
                        false,
                        no_doc,
                        t,
                        |this, _, window, cx| this.export_html_dialog(window, cx),
                        cx,
                    ))
                    .child(self.menu_item_row(
                        109,
                        "导出为 Typst 源码 (.typ)...".to_owned(),
                        "",
                        false,
                        no_doc,
                        t,
                        |this, _, window, cx| this.export_typst_dialog(window, cx),
                        cx,
                    ))
                    .child(self.menu_item_row(
                        110,
                        "导出为纯文本 (.txt)...".to_owned(),
                        "",
                        false,
                        no_doc,
                        t,
                        |this, _, window, cx| this.export_txt_dialog(window, cx),
                        cx,
                    ))
                    .child(self.menu_sep(t))
                    .child(self.menu_item_row(
                        111,
                        "打印 / 另存为 PDF...".to_owned(),
                        "Ctrl+P",
                        false,
                        no_doc,
                        t,
                        |this, _, window, cx| this.print_document(window, cx),
                        cx,
                    ))
                    .child(self.menu_sep(t))
                    .child(self.menu_item_row(
                        114,
                        "设置（字体 / 临时目录 / 图床）...".to_owned(),
                        "Ctrl+,",
                        false,
                        false,
                        t,
                        |this, _, window, cx| this.open_settings(window, cx),
                        cx,
                    ))
                    .child(self.menu_sep(t))
                    .child(self.menu_item_row(
                        112,
                        "关闭当前文稿".to_owned(),
                        "Ctrl+W",
                        false,
                        no_doc,
                        t,
                        |this, _, window, cx| {
                            this.request_action(PendingAction::GoWelcome, window, cx);
                        },
                        cx,
                    ))
                    .child(self.menu_item_row(
                        113,
                        "退出 Velo-MD".to_owned(),
                        "Ctrl+Q",
                        false,
                        false,
                        t,
                        |this, _, window, cx| {
                            this.request_action(PendingAction::QuitApp, window, cx);
                        },
                        cx,
                    ));
            }
            MenuId::Edit => {
                let can_undo = !no_doc && self.can_undo_any(cx);
                let can_redo = !no_doc && self.can_redo_any();
                panel = panel
                    .child(self.menu_item_row(
                        201,
                        "撤销".to_owned(),
                        "Ctrl+Z",
                        false,
                        !can_undo,
                        t,
                        |this, _, window, cx| {
                            this.perform_undo(window, cx);
                        },
                        cx,
                    ))
                    .child(self.menu_item_row(
                        202,
                        "重做".to_owned(),
                        "Ctrl+Y",
                        false,
                        !can_redo,
                        t,
                        |this, _, window, cx| {
                            this.perform_redo(window, cx);
                        },
                        cx,
                    ))
                    .child(self.menu_sep(t))
                    .child(self.menu_item_row(
                        208,
                        "粘贴 / 粘贴剪贴板图片".to_owned(),
                        "Ctrl+V",
                        false,
                        false,
                        t,
                        |this, _, window, cx| this.paste_from_clipboard(window, cx),
                        cx,
                    ))
                    .child(self.menu_item_row(
                        203,
                        "复制全文 Markdown".to_owned(),
                        "",
                        false,
                        no_doc,
                        t,
                        |this, _, window, cx| {
                            this.commit_active_block(Some(window), cx);
                            let full = this.doc.full_text();
                            cx.write_to_clipboard(ClipboardItem::new_string(full));
                            this.show_toast("✓ 已复制全文 Markdown 到剪贴板", false);
                            cx.notify();
                        },
                        cx,
                    ))
                    .child(self.menu_item_row(
                        210,
                        "在上方插入新段落".to_owned(),
                        "Ctrl+Shift+Enter",
                        false,
                        no_doc,
                        t,
                        |this, _, window, cx| {
                            let anchor = this.active_block.or(this.selected_block);
                            this.insert_and_edit_before(anchor, window, cx);
                        },
                        cx,
                    ))
                    .child(self.menu_item_row(
                        204,
                        "在下方插入新段落".to_owned(),
                        "Ctrl+Enter",
                        false,
                        no_doc,
                        t,
                        |this, _, window, cx| {
                            let anchor = this.active_block.or(this.selected_block);
                            this.insert_and_edit_after(anchor, window, cx);
                        },
                        cx,
                    ))
                    .child(self.menu_item_row(
                        205,
                        "删除当前段落块".to_owned(),
                        "",
                        false,
                        no_doc || (self.active_block.is_none() && self.selected_block.is_none()),
                        t,
                        |this, _, window, cx| {
                            if this.active_block.is_some() {
                                this.delete_active_block(window, cx);
                            } else if let Some(ix) = this.selected_block {
                                this.active_block = Some(ix);
                                this.delete_active_block(window, cx);
                            }
                        },
                        cx,
                    ))
                    .child(self.menu_sep(t))
                    .child(self.menu_item_row(
                        206,
                        "查找...".to_owned(),
                        "Ctrl+F",
                        false,
                        no_doc,
                        t,
                        |this, _, window, cx| this.open_search(false, window, cx),
                        cx,
                    ))
                    .child(self.menu_item_row(
                        207,
                        "查找并替换...".to_owned(),
                        "Ctrl+H",
                        false,
                        no_doc,
                        t,
                        |this, _, window, cx| this.open_search(true, window, cx),
                        cx,
                    ))
                    .child(self.menu_sep(t))
                    .child(self.menu_item_row(
                        209,
                        "首选项 / 设置...".to_owned(),
                        "Ctrl+,",
                        false,
                        false,
                        t,
                        |this, _, window, cx| this.open_settings(window, cx),
                        cx,
                    ));
            }
            MenuId::Paragraph => {
                panel = panel
                    .child(self.menu_item_row(
                        301,
                        "一级标题 (H1)".to_owned(),
                        "Ctrl+1",
                        false,
                        no_doc,
                        t,
                        |this, _, window, cx| this.apply_block_action(BlockFormat::Heading(1), window, cx),
                        cx,
                    ))
                    .child(self.menu_item_row(
                        302,
                        "二级标题 (H2)".to_owned(),
                        "Ctrl+2",
                        false,
                        no_doc,
                        t,
                        |this, _, window, cx| this.apply_block_action(BlockFormat::Heading(2), window, cx),
                        cx,
                    ))
                    .child(self.menu_item_row(
                        303,
                        "三级标题 (H3)".to_owned(),
                        "Ctrl+3",
                        false,
                        no_doc,
                        t,
                        |this, _, window, cx| this.apply_block_action(BlockFormat::Heading(3), window, cx),
                        cx,
                    ))
                    .child(self.menu_item_row(
                        304,
                        "四级标题 (H4)".to_owned(),
                        "Ctrl+4",
                        false,
                        no_doc,
                        t,
                        |this, _, window, cx| this.apply_block_action(BlockFormat::Heading(4), window, cx),
                        cx,
                    ))
                    .child(self.menu_item_row(
                        305,
                        "正文段落".to_owned(),
                        "Ctrl+0",
                        false,
                        no_doc,
                        t,
                        |this, _, window, cx| this.apply_block_action(BlockFormat::Paragraph, window, cx),
                        cx,
                    ))
                    .child(self.menu_sep(t))
                    .child(self.menu_item_row(
                        306,
                        "围栏代码块".to_owned(),
                        "Ctrl+Shift+K",
                        false,
                        no_doc,
                        t,
                        |this, _, window, cx| this.apply_block_action(BlockFormat::CodeBlock, window, cx),
                        cx,
                    ))
                    .child(self.menu_item_row(
                        307,
                        "独立公式块 ($$)".to_owned(),
                        "Ctrl+Shift+M",
                        false,
                        no_doc,
                        t,
                        |this, _, window, cx| this.apply_block_action(BlockFormat::MathBlock, window, cx),
                        cx,
                    ))
                    .child(self.menu_item_row(
                        308,
                        "引用块 (>)".to_owned(),
                        "Ctrl+Shift+Q",
                        false,
                        no_doc,
                        t,
                        |this, _, window, cx| this.apply_block_action(BlockFormat::Quote, window, cx),
                        cx,
                    ))
                    .child(self.menu_sep(t))
                    .child(self.menu_item_row(
                        309,
                        "无序列表 (-)".to_owned(),
                        "Ctrl+Shift+U",
                        false,
                        no_doc,
                        t,
                        |this, _, window, cx| this.apply_block_action(BlockFormat::BulletList, window, cx),
                        cx,
                    ))
                    .child(self.menu_item_row(
                        310,
                        "有序列表 (1.)".to_owned(),
                        "Ctrl+Shift+7",
                        false,
                        no_doc,
                        t,
                        |this, _, window, cx| this.apply_block_action(BlockFormat::OrderedList, window, cx),
                        cx,
                    ))
                    .child(self.menu_item_row(
                        311,
                        "任务清单 (- [ ])".to_owned(),
                        "Ctrl+Shift+X",
                        false,
                        no_doc,
                        t,
                        |this, _, window, cx| this.apply_block_action(BlockFormat::TaskList, window, cx),
                        cx,
                    ))
                    .child(self.menu_item_row(
                        312,
                        "插入 GFM 表格".to_owned(),
                        "Ctrl+Shift+T",
                        false,
                        no_doc,
                        t,
                        |this, _, window, cx| this.apply_block_action(BlockFormat::Table, window, cx),
                        cx,
                    ))
                    .child(self.menu_item_row(
                        313,
                        "水平分割线 (---)".to_owned(),
                        "",
                        false,
                        no_doc,
                        t,
                        |this, _, window, cx| {
                            this.apply_block_action(BlockFormat::HorizontalRule, window, cx)
                        },
                        cx,
                    ));
            }
            MenuId::Format => {
                panel = panel
                    .child(self.menu_item_row(
                        401,
                        "加粗 (**)".to_owned(),
                        "Ctrl+B",
                        false,
                        no_doc,
                        t,
                        |this, _, window, cx| this.apply_inline_action(InlineFormat::Bold, window, cx),
                        cx,
                    ))
                    .child(self.menu_item_row(
                        402,
                        "斜体 (*)".to_owned(),
                        "Ctrl+I",
                        false,
                        no_doc,
                        t,
                        |this, _, window, cx| this.apply_inline_action(InlineFormat::Italic, window, cx),
                        cx,
                    ))
                    .child(self.menu_item_row(
                        403,
                        "删除线 (~~)".to_owned(),
                        "Alt+Shift+5",
                        false,
                        no_doc,
                        t,
                        |this, _, window, cx| this.apply_inline_action(InlineFormat::Strike, window, cx),
                        cx,
                    ))
                    .child(self.menu_item_row(
                        404,
                        "行内代码 (`)".to_owned(),
                        "Ctrl+`",
                        false,
                        no_doc,
                        t,
                        |this, _, window, cx| this.apply_inline_action(InlineFormat::Code, window, cx),
                        cx,
                    ))
                    .child(self.menu_item_row(
                        405,
                        "行内公式 ($)".to_owned(),
                        "Ctrl+M",
                        false,
                        no_doc,
                        t,
                        |this, _, window, cx| this.apply_inline_action(InlineFormat::Math, window, cx),
                        cx,
                    ))
                    .child(self.menu_sep(t))
                    .child(self.menu_item_row(
                        406,
                        "插入超链接".to_owned(),
                        "Ctrl+K",
                        false,
                        no_doc,
                        t,
                        |this, _, window, cx| this.apply_inline_action(InlineFormat::Link, window, cx),
                        cx,
                    ))
                    .child(self.menu_item_row(
                        407,
                        "插入本地图片...".to_owned(),
                        "Ctrl+Shift+I",
                        false,
                        no_doc,
                        t,
                        |this, _, window, cx| this.insert_image_dialog(window, cx),
                        cx,
                    ))
                    .child(self.menu_item_row(
                        409,
                        "从剪贴板粘贴图片".to_owned(),
                        "Ctrl+V",
                        false,
                        false,
                        t,
                        |this, _, window, cx| this.paste_image_from_clipboard_action(window, cx),
                        cx,
                    ))
                    .child(self.menu_sep(t))
                    .child(self.menu_item_row(
                        408,
                        "清除行内格式".to_owned(),
                        "",
                        false,
                        no_doc,
                        t,
                        |this, _, window, cx| this.apply_inline_action(InlineFormat::Clear, window, cx),
                        cx,
                    ));
            }
            MenuId::View => {
                panel = panel
                    .child(self.menu_item_row(
                        501,
                        "流式视图模式 (所见即所得)".to_owned(),
                        "",
                        self.view_mode == ViewMode::Live,
                        no_doc,
                        t,
                        |this, _, window, cx| this.set_view_mode(ViewMode::Live, window, cx),
                        cx,
                    ))
                    .child(self.menu_item_row(
                        502,
                        "分栏对照模式 (源码 + 预览)".to_owned(),
                        "Ctrl+Shift+D",
                        self.view_mode == ViewMode::Split,
                        no_doc,
                        t,
                        |this, _, window, cx| this.set_view_mode(ViewMode::Split, window, cx),
                        cx,
                    ))
                    .child(self.menu_item_row(
                        503,
                        "纯源码模式".to_owned(),
                        "Ctrl+/",
                        self.view_mode == ViewMode::Source,
                        no_doc,
                        t,
                        |this, _, window, cx| this.set_view_mode(ViewMode::Source, window, cx),
                        cx,
                    ))
                    .child(self.menu_sep(t))
                    .child(self.menu_item_row(
                        504,
                        "显示左侧边栏".to_owned(),
                        "Ctrl+\\",
                        self.sidebar_open && !self.zen_mode,
                        no_doc,
                        t,
                        |this, _, _window, cx| {
                            this.zen_mode = false;
                            this.sidebar_open = !this.sidebar_open;
                            cx.notify();
                        },
                        cx,
                    ))
                    .child(self.menu_item_row(
                        505,
                        "显示快捷操作工具栏".to_owned(),
                        "Ctrl+Shift+B",
                        self.toolbar_open && !self.zen_mode,
                        no_doc,
                        t,
                        |this, _, _window, cx| {
                            this.toolbar_open = !this.toolbar_open;
                            cx.notify();
                        },
                        cx,
                    ))
                    .child(self.menu_sep(t))
                    .child(self.menu_item_row(
                        506,
                        "侧边栏：文件树".to_owned(),
                        "",
                        self.sidebar_tab == 0,
                        no_doc,
                        t,
                        |this, _, _window, cx| {
                            this.zen_mode = false;
                            this.sidebar_open = true;
                            this.sidebar_tab = 0;
                            cx.notify();
                        },
                        cx,
                    ))
                    .child(self.menu_item_row(
                        507,
                        "侧边栏：文档大纲".to_owned(),
                        "",
                        self.sidebar_tab == 1,
                        no_doc,
                        t,
                        |this, _, _window, cx| {
                            this.zen_mode = false;
                            this.sidebar_open = true;
                            this.sidebar_tab = 1;
                            cx.notify();
                        },
                        cx,
                    ))
                    .child(self.menu_item_row(
                        508,
                        "侧边栏：跳行与指标".to_owned(),
                        "",
                        self.sidebar_tab == 2,
                        no_doc,
                        t,
                        |this, _, _window, cx| {
                            this.zen_mode = false;
                            this.sidebar_open = true;
                            this.sidebar_tab = 2;
                            cx.notify();
                        },
                        cx,
                    ))
                    .child(self.menu_sep(t))
                    .child(self.menu_item_row(
                        509,
                        "专注模式 (Zen Mode)".to_owned(),
                        "Ctrl+Shift+E",
                        self.zen_mode,
                        no_doc,
                        t,
                        |this, _, _window, cx| {
                            this.zen_mode = !this.zen_mode;
                            cx.notify();
                        },
                        cx,
                    ))
                    .child(self.menu_item_row(
                        510,
                        if self.dark {
                            "切换暖白纸感主题".to_owned()
                        } else {
                            "切换暗黑极客主题".to_owned()
                        },
                        "Ctrl+Shift+L",
                        false,
                        false,
                        t,
                        |this, _, _window, cx| {
                            this.set_dark_mode(!this.dark, cx);
                        },
                        cx,
                    ));
            }
            MenuId::Help => {
                panel = panel
                    .child(self.menu_item_row(
                        601,
                        "快捷键与交互指南".to_owned(),
                        "F1",
                        self.help_open,
                        false,
                        t,
                        |this, _, _window, cx| {
                            this.about_open = false;
                            this.help_open = true;
                            cx.notify();
                        },
                        cx,
                    ))
                    .child(self.menu_sep(t))
                    .child(self.menu_item_row(
                        602,
                        "打开交互演示文稿 (Showcase)".to_owned(),
                        "",
                        false,
                        false,
                        t,
                        |this, _, window, cx| this.load_showcase_now(window, cx),
                        cx,
                    ))
                    .child(self.menu_item_row(
                        603,
                        "生成 50MB 极限压测文稿".to_owned(),
                        "",
                        false,
                        false,
                        t,
                        |this, _, window, cx| this.load_stress_now(window, cx),
                        cx,
                    ))
                    .child(self.menu_item_row(
                        604,
                        "返回欢迎启动台".to_owned(),
                        "",
                        false,
                        no_doc,
                        t,
                        |this, _, window, cx| {
                            this.request_action(PendingAction::GoWelcome, window, cx);
                        },
                        cx,
                    ))
                    .child(self.menu_sep(t))
                    .child(self.menu_item_row(
                        605,
                        if self.update_state.available_version().is_some() {
                            "关于 Velo-MD  ● 有新版本".to_owned()
                        } else {
                            "关于 Velo-MD".to_owned()
                        },
                        "",
                        self.about_open,
                        false,
                        t,
                        |this, _, _window, cx| {
                            this.help_open = false;
                            this.about_open = true;
                            this.update_banner_visible = false;
                            cx.notify();
                        },
                        cx,
                    ));
            }
        }

        div()
            .id("menu-backdrop")
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .flex()
            .flex_col()
            .items_start()
            .pt(px(MENUBAR_HEIGHT + 2.0))
            .pl(px(panel_left))
            .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                this.close_menu(cx);
            }))
            .child(panel)
    }

    // ---------------------------------------------------------------- 第二行：常见操作快捷工具栏

    fn tool_btn(
        &self,
        id_num: usize,
        hint: &'static str,
        disabled: bool,
        highlighted: bool,
        icon_el: AnyElement,
        t: Theme,
        on_click: impl Fn(&mut Self, &ClickEvent, &mut Window, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mut el = div()
            .id(("tool-btn", id_num))
            .h(px(26.0))
            .min_w(px(28.0))
            .px(px(6.0))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(5.0))
            .bg(rgb(if highlighted {
                t.accent_soft_bg
            } else {
                t.bg_sidebar
            }));

        if !disabled {
            el = el
                .cursor_pointer()
                .hover(move |s| s.bg(rgb(t.bg_hover)))
                .on_hover(cx.listener(move |this, hovered: &bool, _window, cx| {
                    if *hovered {
                        this.hovered_hint = Some(hint);
                        cx.notify();
                    } else if this.hovered_hint == Some(hint) {
                        this.hovered_hint = None;
                        cx.notify();
                    }
                }))
                .on_click(cx.listener(move |this, ev, window, cx| {
                    this.open_menu = None;
                    on_click(this, ev, window, cx);
                }));
        }

        el.child(icon_el).into_any_element()
    }

    fn tool_sep(&self, t: Theme) -> AnyElement {
        div()
            .w(px(1.0))
            .h(px(16.0))
            .mx(px(4.0))
            .bg(rgb(t.border_subtle))
            .into_any_element()
    }

    /// 常见文件快捷按钮 + Markdown 排版快捷工具栏（对齐参考截图双排紧凑桌面风）。
    fn quick_toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme();
        let fg = t.text_secondary;
        let muted = t.text_muted;
        let dirty = self.has_unsaved_changes(cx);
        let can_undo = self.can_undo_any(cx);
        let can_redo = self.can_redo_any();
        let save_color = if dirty { t.accent_bar } else { fg };

        let right_hint = self.hovered_hint.unwrap_or(match self.view_mode {
            ViewMode::Live => "流式视图 · 单击段落切源码，↑/↓ 跨段游走，Esc 写回",
            ViewMode::Split => "分栏对照 · 左源码实时同步右预览，↑/↓ 跨段游走",
            ViewMode::Source => "纯源码模式 · 原样直编 · ↑/↓ 跨段游走",
        });

        div()
            .h(px(TOOLBAR_HEIGHT))
            .w_full()
            .px(px(10.0))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(2.0))
            .bg(rgb(t.bg_sidebar))
            // Group 1: 高频文件快捷按钮（新建 / 打开 / 打开文件夹 / 保存 / 导出 / 打印）
            .child(self.tool_btn(
                1,
                "新建空白文稿 (Ctrl+N)",
                false,
                false,
                Icon::new(IconName::File).small().text_color(rgb(fg)).into_any_element(),
                t,
                |this, _, window, cx| this.request_action(PendingAction::New, window, cx),
                cx,
            ))
            .child(self.tool_btn(
                2,
                "打开本地文件 (Ctrl+O)",
                false,
                false,
                Icon::new(IconName::FolderOpen)
                    .small()
                    .text_color(rgb(fg))
                    .into_any_element(),
                t,
                |this, _, window, cx| this.request_action(PendingAction::Open, window, cx),
                cx,
            ))
            .child(self.tool_btn(
                3,
                "打开文件夹到左侧文件树 (Ctrl+Shift+O)",
                false,
                self.workspace_folder.is_some() && self.sidebar_tab == 0,
                Icon::new(IconName::Folder).small().text_color(rgb(fg)).into_any_element(),
                t,
                |this, _, window, cx| this.open_folder_dialog(window, cx),
                cx,
            ))
            .child(self.tool_btn(
                4,
                "保存文稿 (Ctrl+S)",
                false,
                dirty,
                icon_save_disk(save_color, dirty, t.amber),
                t,
                |this, _, window, cx| {
                    let _ = this.save(window, cx);
                },
                cx,
            ))
            .child(self.tool_btn(
                5,
                "导出为自包含 HTML（含离线 Typst 公式）",
                false,
                false,
                Icon::new(IconName::ExternalLink)
                    .small()
                    .text_color(rgb(fg))
                    .into_any_element(),
                t,
                |this, _, window, cx| this.export_html_dialog(window, cx),
                cx,
            ))
            .child(self.tool_btn(
                6,
                "打印 / 另存为 PDF (Ctrl+P)",
                false,
                false,
                icon_printer(fg),
                t,
                |this, _, window, cx| this.print_document(window, cx),
                cx,
            ))
            .child(self.tool_sep(t))
            // Group 2: 撤销 / 重做（对齐截图 ↶ ↷）
            .child(self.tool_btn(
                7,
                "撤销 (Ctrl+Z)",
                !can_undo,
                false,
                Icon::new(IconName::Undo2)
                    .small()
                    .text_color(rgb(if can_undo { fg } else { muted }))
                    .into_any_element(),
                t,
                |this, _, window, cx| {
                    this.perform_undo(window, cx);
                },
                cx,
            ))
            .child(self.tool_btn(
                8,
                "重做 (Ctrl+Y)",
                !can_redo,
                false,
                Icon::new(IconName::Redo2)
                    .small()
                    .text_color(rgb(if can_redo { fg } else { muted }))
                    .into_any_element(),
                t,
                |this, _, window, cx| {
                    this.perform_redo(window, cx);
                },
                cx,
            ))
            .child(self.tool_sep(t))
            // Group 3: 文本样式与标题（对齐截图 B I S̶ H）
            .child(self.tool_btn(
                9,
                "加粗 **text** (Ctrl+B)",
                false,
                false,
                div()
                    .text_size(px(13.5))
                    .font_weight(FontWeight::BOLD)
                    .text_color(rgb(fg))
                    .child("B")
                    .into_any_element(),
                t,
                |this, _, window, cx| this.apply_inline_action(InlineFormat::Bold, window, cx),
                cx,
            ))
            .child(self.tool_btn(
                10,
                "斜体 *text* (Ctrl+I)",
                false,
                false,
                div()
                    .text_size(px(13.5))
                    .italic()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(fg))
                    .child("I")
                    .into_any_element(),
                t,
                |this, _, window, cx| this.apply_inline_action(InlineFormat::Italic, window, cx),
                cx,
            ))
            .child(self.tool_btn(
                11,
                "删除线 ~~text~~ (Alt+Shift+5)",
                false,
                false,
                icon_strike_s(fg),
                t,
                |this, _, window, cx| this.apply_inline_action(InlineFormat::Strike, window, cx),
                cx,
            ))
            .child(self.tool_btn(
                12,
                "切换标题层级 H1→H4→正文 (Ctrl+1~4)",
                false,
                false,
                div()
                    .text_size(px(13.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(fg))
                    .child("H")
                    .into_any_element(),
                t,
                |this, _, window, cx| this.apply_block_action(BlockFormat::CycleHeading, window, cx),
                cx,
            ))
            .child(self.tool_sep(t))
            // Group 4: 代码、引用、列表、任务框（对齐截图 </> ❞ •≡ 12≡ ☑）
            .child(self.tool_btn(
                13,
                "围栏代码块 (Ctrl+Shift+K)",
                false,
                false,
                div()
                    .text_size(px(11.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(fg))
                    .child("</>")
                    .into_any_element(),
                t,
                |this, _, window, cx| this.apply_block_action(BlockFormat::CodeBlock, window, cx),
                cx,
            ))
            .child(self.tool_btn(
                14,
                "引用块 > (Ctrl+Shift+Q)",
                false,
                false,
                div()
                    .text_size(px(14.5))
                    .font_weight(FontWeight::BOLD)
                    .text_color(rgb(fg))
                    .child("❞")
                    .into_any_element(),
                t,
                |this, _, window, cx| this.apply_block_action(BlockFormat::Quote, window, cx),
                cx,
            ))
            .child(self.tool_btn(
                15,
                "无序列表 - (Ctrl+Shift+U)",
                false,
                false,
                icon_bullet_list(fg),
                t,
                |this, _, window, cx| this.apply_block_action(BlockFormat::BulletList, window, cx),
                cx,
            ))
            .child(self.tool_btn(
                16,
                "有序列表 1. (Ctrl+Shift+7)",
                false,
                false,
                icon_ordered_list(fg),
                t,
                |this, _, window, cx| this.apply_block_action(BlockFormat::OrderedList, window, cx),
                cx,
            ))
            .child(self.tool_btn(
                17,
                "任务清单 - [ ] (Ctrl+Shift+X)",
                false,
                false,
                icon_task_box(fg),
                t,
                |this, _, window, cx| this.apply_block_action(BlockFormat::TaskList, window, cx),
                cx,
            ))
            .child(self.tool_sep(t))
            // Group 5: 链接、图片、表格、分割线、公式（对齐截图 🔗 🖼 ⊞ — ∑）
            .child(self.tool_btn(
                18,
                "插入超链接 [text](url) (Ctrl+K)",
                false,
                false,
                icon_link_chain(fg),
                t,
                |this, _, window, cx| this.apply_inline_action(InlineFormat::Link, window, cx),
                cx,
            ))
            .child(self.tool_btn(
                19,
                "插入本地图片 (Ctrl+Shift+I，支持 Ctrl+V 直接粘贴截图或拖放图片)",
                false,
                false,
                Icon::new(IconName::Frame)
                    .small()
                    .text_color(rgb(fg))
                    .into_any_element(),
                t,
                |this, _, window, cx| this.insert_image_dialog(window, cx),
                cx,
            ))
            .child(self.tool_btn(
                20,
                "插入 GFM 表格 (Ctrl+Shift+T)",
                false,
                false,
                icon_table_grid(fg),
                t,
                |this, _, window, cx| this.apply_block_action(BlockFormat::Table, window, cx),
                cx,
            ))
            .child(self.tool_btn(
                21,
                "插入水平分割线 ---",
                false,
                false,
                icon_hrule(fg),
                t,
                |this, _, window, cx| {
                    this.apply_block_action(BlockFormat::HorizontalRule, window, cx)
                },
                cx,
            ))
            .child(self.tool_btn(
                22,
                "插入 Typst / LaTeX 数学公式块 $$ (Ctrl+Shift+M)",
                false,
                false,
                div()
                    .text_size(px(14.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(t.accent_bar))
                    .child("∑")
                    .into_any_element(),
                t,
                |this, _, window, cx| this.apply_block_action(BlockFormat::MathBlock, window, cx),
                cx,
            ))
            .child(div().flex_1())
            .child(
                div()
                    .px(px(6.0))
                    .text_size(px(10.5))
                    .text_color(rgb(t.text_muted))
                    .child(right_hint),
            )
    }

    // ---------------------------------------------------------------- 脏文档居中确认弹窗与搜索替换条

    fn dirty_confirm_modal_overlay(
        &self,
        action: PendingAction,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let t = self.theme();
        let is_closing = matches!(action, PendingAction::CloseWindow | PendingAction::QuitApp);
        let doc_name = self
            .doc
            .path()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            .unwrap_or("未命名文稿.md");
        let (title, message, save_label, discard_label) = if is_closing {
            (
                "关闭前是否保存修改？",
                format!(
                    "文稿「{doc_name}」包含未保存的更改。若选择不保存，本次修改将永久丢失。"
                ),
                "保存并退出",
                "不保存直接退出",
            )
        } else {
            (
                "当前文稿存在未保存的修改",
                format!("继续操作前，是否先将对「{doc_name}」的更改原子保存到磁盘？"),
                "保存并继续",
                "放弃修改",
            )
        };
        let action_save = action.clone();
        let action_discard = action;

        div()
            .id("dirty-confirm-backdrop")
            .absolute()
            .inset_0()
            .bg(rgba(t.backdrop_rgba))
            .flex()
            .items_center()
            .justify_center()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|_this, _ev: &MouseDownEvent, _window, cx| {
                    cx.stop_propagation();
                }),
            )
            .on_click(cx.listener(|this, _ev: &ClickEvent, window, cx| {
                cx.stop_propagation();
                this.pending_action = None;
                this.focus_handle.focus(window, cx);
                cx.notify();
            }))
            .child(
                div()
                    .id("dirty-confirm-dialog")
                    .w(px(440.0))
                    .max_w(px(520.0))
                    .rounded(px(12.0))
                    .border_1()
                    .border_color(rgb(t.border_subtle))
                    .bg(rgb(t.bg_elevated))
                    .p(px(20.0))
                    .flex()
                    .flex_col()
                    .gap(px(14.0))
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
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(10.0))
                            .child(
                                div()
                                    .w(px(30.0))
                                    .h(px(30.0))
                                    .rounded(px(8.0))
                                    .bg(rgb(t.amber_soft_bg))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_size(px(15.0))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(rgb(t.amber))
                                    .child("!"),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(2.0))
                                    .child(
                                        div()
                                            .text_size(px(14.5))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(t.text_primary))
                                            .child(title),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(10.5))
                                            .text_color(rgb(t.text_muted))
                                            .child("未保存修改保护 · 原子写入零损毁"),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(12.5))
                            .line_height(px(19.5))
                            .text_color(rgb(t.text_secondary))
                            .child(message),
                    )
                    .child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)))
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_end()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .id("dirty-cancel")
                                    .h(px(30.0))
                                    .px(px(12.0))
                                    .flex()
                                    .items_center()
                                    .rounded(px(6.0))
                                    .bg(rgb(t.bg_code_card))
                                    .border_1()
                                    .border_color(rgb(t.border_hairline))
                                    .text_size(px(11.5))
                                    .text_color(rgb(t.text_secondary))
                                    .cursor_pointer()
                                    .hover(move |s| s.bg(rgb(t.bg_hover)))
                                    .on_click(cx.listener(|this, _ev: &ClickEvent, window, cx| {
                                        cx.stop_propagation();
                                        this.pending_action = None;
                                        this.focus_handle.focus(window, cx);
                                        cx.notify();
                                    }))
                                    .child("取消 (Esc)"),
                            )
                            .child(
                                div()
                                    .id("dirty-discard-continue")
                                    .h(px(30.0))
                                    .px(px(12.0))
                                    .flex()
                                    .items_center()
                                    .rounded(px(6.0))
                                    .bg(rgb(t.danger_bg))
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(t.danger))
                                    .cursor_pointer()
                                    .on_click(cx.listener(
                                        move |this, _ev: &ClickEvent, window, cx| {
                                            cx.stop_propagation();
                                            this.execute_action(
                                                action_discard.clone(),
                                                window,
                                                cx,
                                            );
                                        },
                                    ))
                                    .child(discard_label),
                            )
                            .child(
                                div()
                                    .id("dirty-save-continue")
                                    .h(px(30.0))
                                    .px(px(14.0))
                                    .flex()
                                    .items_center()
                                    .rounded(px(6.0))
                                    .bg(rgb(t.accent))
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(0xFFFF_FFFF))
                                    .cursor_pointer()
                                    .on_click(cx.listener(
                                        move |this, _ev: &ClickEvent, window, cx| {
                                            cx.stop_propagation();
                                            if this.save(window, cx) {
                                                this.execute_action(
                                                    action_save.clone(),
                                                    window,
                                                    cx,
                                                );
                                            }
                                        },
                                    ))
                                    .child(save_label),
                            ),
                    ),
            )
    }

    fn search_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme();
        let total_blocks = self.matches.len();
        let current = if total_blocks == 0 {
            0
        } else {
            self.match_cursor + 1
        };
        let summary = if self.last_query.is_empty() {
            "输入关键词搜索（忽略大小写）".to_owned()
        } else if total_blocks == 0 {
            format!("0 命中 · {:.1}ms", self.search_ms)
        } else {
            format!(
                "{current} / {total_blocks} 块 · {} 处 · {:.1}ms",
                format_commas(self.match_total_hits),
                self.search_ms
            )
        };

        let mut bar = div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .px(px(12.0))
            .py(px(6.0))
            .bg(rgb(t.bg_sidebar))
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                let key = ev.keystroke.key.as_str();
                let m = ev.keystroke.modifiers;
                let cmd = m.control || m.platform;
                if (cmd && !m.alt && key == "v") || (m.shift && !cmd && !m.alt && key == "insert") {
                    cx.stop_propagation();
                    return;
                }
                if key == "escape" {
                    this.close_search(window, cx);
                } else if key == "enter" {
                    let delta = if m.shift { -1 } else { 1 };
                    this.goto_match(delta, cx);
                }
            }))
            .child(
                div()
                    .h(px(28.0))
                    .w_full()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .id("search-toggle-replace")
                            .w(px(20.0))
                            .h(px(20.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(4.0))
                            .cursor_pointer()
                            .hover(move |s| s.bg(rgb(t.bg_hover)))
                            .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                                this.replace_open = !this.replace_open;
                                cx.notify();
                            }))
                            .child(
                                Icon::new(if self.replace_open {
                                    IconName::ChevronDown
                                } else {
                                    IconName::ChevronRight
                                })
                                .xsmall()
                                .text_color(rgb(t.text_muted)),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(11.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(t.accent_bar))
                            .child("查找"),
                    )
                    .child(
                        div()
                            .flex_1()
                            .child(Textarea::new(&self.search_input).h(px(26.0))),
                    )
                    .child(
                        div()
                            .text_size(px(10.5))
                            .text_color(rgb(t.text_muted))
                            .child(summary),
                    )
                    .child(self.nav_button("↑", -1, t, cx))
                    .child(self.nav_button("↓", 1, t, cx))
                    .child(
                        div()
                            .id("search-close")
                            .w(px(22.0))
                            .h(px(22.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(4.0))
                            .text_size(px(11.0))
                            .text_color(rgb(t.text_muted))
                            .cursor_pointer()
                            .hover(move |s| s.bg(rgb(t.bg_hover)))
                            .on_click(cx.listener(|this, _ev: &ClickEvent, window, cx| {
                                this.close_search(window, cx);
                            }))
                            .child("✕"),
                    ),
            );

        if self.replace_open {
            bar = bar.child(
                div()
                    .h(px(28.0))
                    .w_full()
                    .pl(px(28.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .text_size(px(11.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(t.text_secondary))
                            .child("替换"),
                    )
                    .child(
                        div()
                            .flex_1()
                            .child(Textarea::new(&self.replace_input).h(px(26.0))),
                    )
                    .child(
                        div()
                            .id("replace-one-btn")
                            .h(px(24.0))
                            .px(px(9.0))
                            .flex()
                            .items_center()
                            .rounded(px(5.0))
                            .border_1()
                            .border_color(rgb(t.border_subtle))
                            .bg(rgb(t.bg_elevated))
                            .text_size(px(11.0))
                            .text_color(rgb(t.text_primary))
                            .cursor_pointer()
                            .hover(move |s| s.bg(rgb(t.bg_hover)))
                            .on_click(cx.listener(|this, _ev: &ClickEvent, window, cx| {
                                this.replace_current_match(window, cx);
                            }))
                            .child("替换当前"),
                    )
                    .child(
                        div()
                            .id("replace-all-btn")
                            .h(px(24.0))
                            .px(px(9.0))
                            .flex()
                            .items_center()
                            .rounded(px(5.0))
                            .bg(rgb(t.accent))
                            .text_size(px(11.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(0xFFFF_FFFF))
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _ev: &ClickEvent, window, cx| {
                                this.replace_all_matches(window, cx);
                            }))
                            .child("全部替换"),
                    ),
            );
        }

        bar
    }

    fn nav_button(
        &self,
        label: &'static str,
        delta: isize,
        t: Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let which = usize::from(delta > 0);
        div()
            .id(("search-nav", which))
            .w(px(22.0))
            .h(px(22.0))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(4.0))
            .border_1()
            .border_color(rgb(t.border_hairline))
            .text_size(px(11.0))
            .text_color(rgb(t.text_secondary))
            .cursor_pointer()
            .hover(move |s| s.bg(rgb(t.bg_hover)))
            .on_click(cx.listener(move |this, _ev: &ClickEvent, _window, cx| {
                this.goto_match(delta, cx);
            }))
            .child(label)
    }

    // ------------------------------------------------------------------ 侧栏

    fn tab_button(
        &self,
        label: &'static str,
        index: usize,
        t: Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let selected = self.sidebar_tab == index;
        div()
            .id(("tab", index))
            .flex_1()
            .h(px(24.0))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(5.0))
            .text_size(px(11.0))
            .font_weight(if selected {
                FontWeight::SEMIBOLD
            } else {
                FontWeight::NORMAL
            })
            .text_color(rgb(if selected {
                t.text_primary
            } else {
                t.text_muted
            }))
            .bg(rgb(if selected {
                t.bg_elevated
            } else {
                t.bg_frame
            }))
            .cursor_pointer()
            .on_click(cx.listener(move |this, _ev: &ClickEvent, _window, cx| {
                if index == 1 {
                    this.refresh_headings();
                }
                if this.sidebar_tab != index {
                    this.sidebar_tab = index;
                    if this.is_sidebar_scrollbar_dragging() {
                        this.clear_scrollbar_drag();
                    }
                    this.sidebar_scroll.set_offset(Point::new(px(0.0), px(0.0)));
                    this.schedule_sidebar_layout_sync(cx);
                    cx.notify();
                } else if index == 1 {
                    cx.notify();
                }
            }))
            .child(label)
    }

    fn jump_card(
        &self,
        id_num: usize,
        title: String,
        subtitle: &'static str,
        block: usize,
        accent_color: u32,
        t: Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        div()
            .id(("jump-card", id_num))
            .w_full()
            .min_w_0()
            .flex_shrink_0()
            .overflow_hidden()
            .p(px(8.0))
            .rounded(px(7.0))
            .border_1()
            .border_color(rgb(t.border_hairline))
            .bg(rgb(t.bg_canvas))
            .flex()
            .flex_col()
            .gap(px(2.0))
            .cursor_pointer()
            .hover(move |s| s.bg(rgb(t.bg_hover)))
            .on_click(cx.listener(move |this, _ev: &ClickEvent, window, cx| {
                this.jump_to_block(block, ScrollStrategy::Top, window, cx);
            }))
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(6.0))
                    .text_size(px(10.5))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(accent_color))
                            .child(title),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_color(rgb(t.text_muted))
                            .child(format!("#{}", format_commas(block))),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .text_size(px(10.5))
                    .text_color(rgb(t.text_secondary))
                    .child(subtitle),
            )
    }

    fn sidebar(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme();
        let tab = self.sidebar_tab;
        let block_count = self.doc.block_count();

        let list = div()
            .id("sidebar-scroll")
            .w_full()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .overflow_y_scroll()
            .track_scroll(&self.sidebar_scroll)
            .on_scroll(cx.listener(|_this, _ev, _window, cx| {
                cx.notify();
            }))
            .flex()
            .flex_col()
            .pl(px(10.0))
            .pr(px(13.0))
            .pb(px(10.0));

        // 独立 `flex_shrink_0()` 内容列：确保 Taffy/Flexbox 绝不压缩带 `overflow_hidden` 的文件树行高，
        // 展开任意深度目录均可自然撑出滚动溢出并由侧栏滚动条接管。
        let mut content = div()
            .w_full()
            .min_w_0()
            .flex_shrink_0()
            .flex()
            .flex_col()
            .gap(px(3.0));

        if tab == 0 {
            let folder_title = self
                .workspace_folder
                .as_ref()
                .and_then(|p| p.file_name())
                .and_then(|s| s.to_str())
                .map(|s| truncate(s, 12))
                .unwrap_or_else(|| "未打开文件夹".to_owned());

            content = content.child(
                div()
                    .w_full()
                    .min_w_0()
                    .flex_shrink_0()
                    .px(px(4.0))
                    .py(px(3.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(4.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_size(px(10.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(t.text_muted))
                            .child(format!("WORKSPACE · {folder_title}")),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(4.0))
                            .child(
                                div()
                                    .id("sidebar-open-folder-btn")
                                    .flex_shrink_0()
                                    .px(px(6.0))
                                    .py(px(1.5))
                                    .rounded(px(4.0))
                                    .bg(rgb(t.bg_elevated))
                                    .border_1()
                                    .border_color(rgb(t.border_hairline))
                                    .text_size(px(9.5))
                                    .text_color(rgb(t.text_secondary))
                                    .cursor_pointer()
                                    .hover(move |s| s.bg(rgb(t.bg_hover)))
                                    .on_click(cx.listener(|this, _ev: &ClickEvent, window, cx| {
                                        this.open_folder_dialog(window, cx);
                                    }))
                                    .child("打开"),
                            )
                            .child(
                                div()
                                    .id("sidebar-refresh-folder-btn")
                                    .flex_shrink_0()
                                    .px(px(5.0))
                                    .py(px(1.5))
                                    .rounded(px(4.0))
                                    .bg(rgb(t.bg_elevated))
                                    .border_1()
                                    .border_color(rgb(t.border_hairline))
                                    .text_size(px(9.5))
                                    .text_color(rgb(t.text_secondary))
                                    .cursor_pointer()
                                    .hover(move |s| s.bg(rgb(t.bg_hover)))
                                    .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                                        this.refresh_folder_tree(cx);
                                    }))
                                    .child("刷新"),
                            ),
                    ),
            );

            if self.workspace_folder.is_none() {
                content = content.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .flex_shrink_0()
                        .overflow_hidden()
                        .p(px(10.0))
                        .rounded(px(7.0))
                        .border_1()
                        .border_color(rgb(t.border_hairline))
                        .bg(rgb(t.bg_canvas))
                        .flex()
                        .flex_col()
                        .gap(px(8.0))
                        .child(
                            div()
                                .w_full()
                                .min_w_0()
                                .text_size(px(11.0))
                                .line_height(px(16.5))
                                .text_color(rgb(t.text_muted))
                                .child("尚未打开本地文件夹。打开工作区目录后，可在此快速浏览并切换所有 Markdown 文档。"),
                        )
                        .child(
                            div()
                                .id("sidebar-pick-folder-cta")
                                .w_full()
                                .min_w_0()
                                .flex_shrink_0()
                                .overflow_hidden()
                                .h(px(28.0))
                                .px(px(8.0))
                                .rounded(px(5.0))
                                .bg(rgb(t.accent))
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_size(px(11.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(0xFFFF_FFFF))
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _ev: &ClickEvent, window, cx| {
                                    this.open_folder_dialog(window, cx);
                                }))
                                .child("打开文件夹 (Ctrl+Shift+O)"),
                        ),
                );
            } else if self.folder_entries.is_empty() {
                content = content.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .flex_shrink_0()
                        .overflow_hidden()
                        .px(px(8.0))
                        .py(px(10.0))
                        .rounded(px(6.0))
                        .bg(rgb(t.bg_canvas))
                        .text_size(px(11.0))
                        .text_color(rgb(t.text_muted))
                        .child("该文件夹下暂无 Markdown / 文本文件。"),
                );
            } else {
                let current_path = self.doc.path().map(PathBuf::from);
                let shown_count = self.folder_entries.len().min(SIDEBAR_TREE_RENDER_CAP);
                for (ei, entry) in self.folder_entries.iter().enumerate().take(shown_count) {
                    let indent = 6.0 + (entry.depth as f32) * 12.0;
                    let path_clone = entry.path.clone();
                    let is_dir = entry.is_dir;
                    let is_expanded = is_dir && self.expanded_dirs.contains(&entry.path);
                    let is_current = !is_dir && current_path.as_ref() == Some(&entry.path);
                    let max_name_chars = 30usize.saturating_sub(entry.depth * 2).max(14);
                    let label = truncate(&entry.name, max_name_chars);

                    let icon_el: AnyElement = if is_dir {
                        Icon::new(if is_expanded {
                            IconName::FolderOpen
                        } else {
                            IconName::FolderClosed
                        })
                        .xsmall()
                        .text_color(rgb(t.amber))
                        .into_any_element()
                    } else {
                        Icon::new(IconName::FileText)
                            .xsmall()
                            .text_color(rgb(if is_current {
                                t.accent_bar
                            } else {
                                t.text_muted
                            }))
                            .into_any_element()
                    };

                    content = content.child(
                        div()
                            .id(("tree-entry", ei))
                            .w_full()
                            .min_w_0()
                            .flex_shrink_0()
                            .overflow_hidden()
                            .h(px(25.0))
                            .pl(px(indent))
                            .pr(px(6.0))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(5.0))
                            .rounded(px(5.0))
                            .bg(rgb(if is_current {
                                t.accent_soft_bg
                            } else {
                                t.bg_sidebar
                            }))
                            .text_size(px(11.5))
                            .font_weight(if is_current || is_dir {
                                FontWeight::MEDIUM
                            } else {
                                FontWeight::NORMAL
                            })
                            .text_color(rgb(if is_current {
                                t.accent_bar
                            } else if is_dir {
                                t.text_primary
                            } else {
                                t.text_secondary
                            }))
                            .cursor_pointer()
                            .hover(move |s| s.bg(rgb(t.bg_hover)))
                            .on_click(cx.listener(move |this, _ev: &ClickEvent, window, cx| {
                                if is_dir {
                                    this.toggle_folder_dir(path_clone.clone(), cx);
                                } else {
                                    this.request_action(
                                        PendingAction::OpenPath(path_clone.clone()),
                                        window,
                                        cx,
                                    );
                                }
                            }))
                            .child(if is_dir {
                                div()
                                    .flex_shrink_0()
                                    .flex()
                                    .items_center()
                                    .child(
                                        Icon::new(if is_expanded {
                                            IconName::ChevronDown
                                        } else {
                                            IconName::ChevronRight
                                        })
                                        .xsmall()
                                        .text_color(rgb(t.text_muted)),
                                    )
                                    .into_any_element()
                            } else {
                                div().w(px(10.0)).flex_shrink_0().into_any_element()
                            })
                            .child(div().flex_shrink_0().flex().items_center().child(icon_el))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .child(label),
                            ),
                    );
                }
                if self.folder_entries.len() > shown_count {
                    content = content.child(
                        div()
                            .w_full()
                            .min_w_0()
                            .flex_shrink_0()
                            .h(px(22.0))
                            .px(px(6.0))
                            .flex()
                            .items_center()
                            .text_size(px(10.0))
                            .text_color(rgb(t.text_muted))
                            .child(format!(
                                "… 已显示前 {} / {} 项",
                                format_commas(shown_count),
                                format_commas(self.folder_entries.len())
                            )),
                    );
                }
            }

            if !self.recent_files.is_empty() {
                content = content.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .flex_shrink_0()
                        .overflow_hidden()
                        .mt(px(10.0))
                        .px(px(4.0))
                        .py(px(3.0))
                        .text_size(px(10.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(t.text_muted))
                        .child("RECENT FILES"),
                );
                for (ri, rpath) in self.recent_files.iter().take(6).enumerate() {
                    let rname = rpath
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("文档")
                        .to_owned();
                    let target = rpath.clone();
                    content = content.child(
                        div()
                            .id(("recent-sb", ri))
                            .w_full()
                            .min_w_0()
                            .flex_shrink_0()
                            .overflow_hidden()
                            .h(px(24.0))
                            .px(px(6.0))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .rounded(px(5.0))
                            .text_size(px(11.0))
                            .text_color(rgb(t.text_secondary))
                            .cursor_pointer()
                            .hover(move |s| s.bg(rgb(t.bg_hover)))
                            .on_click(cx.listener(move |this, _ev: &ClickEvent, window, cx| {
                                this.request_action(
                                    PendingAction::OpenPath(target.clone()),
                                    window,
                                    cx,
                                );
                            }))
                            .child(
                                div().flex_shrink_0().flex().items_center().child(
                                    Icon::new(IconName::FileText)
                                        .xsmall()
                                        .text_color(rgb(t.text_muted)),
                                ),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .child(truncate(&rname, 24)),
                            ),
                    );
                }
            }
        } else if tab == 1 {
            // 实时融合激活编辑块尚未提交的草稿标题，保证键入 `# 标题` 即刻显示在大纲中。
            let display_headings: Vec<HeadingEntry> = if let Some(active_ix) = self.active_block {
                let draft = self.input.read(cx).value().to_string();
                let mut draft_heads = Vec::new();
                Document::extract_headings_from_str(
                    &draft,
                    active_ix,
                    active_ix == 0,
                    &mut draft_heads,
                    64,
                );
                let mut merged = Vec::with_capacity(self.headings.len() + draft_heads.len());
                let mut inserted = false;
                for h in &self.headings {
                    if h.block == active_ix {
                        if !inserted {
                            merged.extend(draft_heads.iter().cloned());
                            inserted = true;
                        }
                        continue;
                    }
                    if !inserted && h.block > active_ix {
                        merged.extend(draft_heads.iter().cloned());
                        inserted = true;
                    }
                    merged.push(h.clone());
                }
                if !inserted {
                    merged.extend(draft_heads);
                }
                merged
            } else {
                self.headings.clone()
            };

            let focus_ix = self.active_block.or(self.selected_block);
            let active_toc_n =
                focus_ix.and_then(|fix| display_headings.iter().rposition(|h| h.block <= fix));

            content = content.child(
                div()
                    .w_full()
                    .min_w_0()
                    .flex_shrink_0()
                    .overflow_hidden()
                    .px(px(6.0))
                    .py(px(4.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(10.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(t.text_muted))
                            .child(format!("DOCUMENT OUTLINE ({})", display_headings.len())),
                    )
                    .child(
                        div()
                            .id("outline-refresh-btn")
                            .px(px(5.0))
                            .py(px(1.5))
                            .rounded(px(4.0))
                            .bg(rgb(t.bg_elevated))
                            .border_1()
                            .border_color(rgb(t.border_hairline))
                            .text_size(px(9.5))
                            .text_color(rgb(t.text_secondary))
                            .cursor_pointer()
                            .hover(move |s| s.bg(rgb(t.bg_hover)))
                            .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                                this.refresh_headings();
                                cx.notify();
                            }))
                            .child("刷新"),
                    ),
            );
            if display_headings.is_empty() {
                content = content.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .flex_shrink_0()
                        .overflow_hidden()
                        .px(px(8.0))
                        .py(px(10.0))
                        .rounded(px(6.0))
                        .bg(rgb(t.bg_canvas))
                        .text_size(px(11.0))
                        .line_height(px(16.5))
                        .text_color(rgb(t.text_muted))
                        .child("当前文档暂无 # 或 Setext 标题，可在「指标」页签中按比例快速定位。"),
                );
            } else {
                let mut toc_col = div()
                    .w_full()
                    .min_w_0()
                    .flex_shrink_0()
                    .flex()
                    .flex_col()
                    .gap(px(4.0));
                for (n, heading) in display_headings.iter().enumerate().take(1024) {
                    let indent = 6.0 + f32::from(heading.level.saturating_sub(1).min(4)) * 9.0;
                    let block = heading.block;
                    let title = truncate(&heading.title, 140);
                    let is_h1 = heading.level == 1;
                    let is_h2 = heading.level == 2;
                    let is_current = active_toc_n == Some(n);
                    let text_sz = if is_h1 {
                        12.5
                    } else if is_h2 {
                        12.0
                    } else {
                        11.5
                    };
                    let text_lh = if is_h1 { 18.5 } else { 17.5 };
                    let dot_color = if is_current {
                        t.accent_bar
                    } else if is_h1 {
                        t.text_primary
                    } else {
                        t.border_subtle
                    };

                    toc_col = toc_col.child(
                        div()
                            .id(("toc", n))
                            .w_full()
                            .min_w_0()
                            .flex_shrink_0()
                            .py(px(5.5))
                            .pl(px(indent))
                            .pr(px(8.0))
                            .flex()
                            .flex_row()
                            .items_start()
                            .gap(px(6.0))
                            .rounded(px(6.0))
                            .bg(rgb(if is_current {
                                t.accent_soft_bg
                            } else {
                                t.bg_sidebar
                            }))
                            .font_weight(if is_h1 || is_current {
                                FontWeight::SEMIBOLD
                            } else if is_h2 {
                                FontWeight::MEDIUM
                            } else {
                                FontWeight::NORMAL
                            })
                            .text_color(rgb(if is_current {
                                t.accent_bar
                            } else if is_h1 {
                                t.text_primary
                            } else {
                                t.text_secondary
                            }))
                            .cursor_pointer()
                            .hover(move |s| s.bg(rgb(t.bg_hover)))
                            .on_click(cx.listener(move |this, _ev: &ClickEvent, window, cx| {
                                this.jump_to_block(block, ScrollStrategy::Top, window, cx);
                            }))
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .w(px(if is_current { 3.0 } else { 4.0 }))
                                    .h(px(if is_current { 12.0 } else { 4.0 }))
                                    .mt(px(if is_current { 3.0 } else { 6.5 }))
                                    .rounded(px(2.0))
                                    .bg(rgb(dot_color)),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_size(px(text_sz))
                                    .line_height(px(text_lh))
                                    .child(StyledText::new(title)),
                            ),
                    );
                }
                content = content.child(toc_col);
            }
        } else {
            let stats = self.doc.stats;
            let hard = self.doc.hard_splits.iter().filter(|h| **h).count();
            let last = block_count.saturating_sub(1);

            content = content
                .child(
                    div()
                        .w_full()
                        .min_w_0()
                        .flex_shrink_0()
                        .overflow_hidden()
                        .px(px(2.0))
                        .py(px(3.0))
                        .text_size(px(10.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(t.text_muted))
                        .child("VIRTUALLIST INSTANT SEEK"),
                )
                .child(self.jump_card(
                    0,
                    "文档头部 · 0%".to_owned(),
                    "秒达首块概览区",
                    0,
                    t.accent_bar,
                    t,
                    cx,
                ))
                .child(self.jump_card(
                    1,
                    "四分之一 · 25%".to_owned(),
                    "快速跳至前中段",
                    last / 4,
                    t.emerald,
                    t,
                    cx,
                ))
                .child(self.jump_card(
                    2,
                    "文档中段 · 50%".to_owned(),
                    "检验大文档中段零卡顿编辑",
                    last / 2,
                    t.accent_bar,
                    t,
                    cx,
                ))
                .child(self.jump_card(
                    3,
                    "文档尾部 · 100%".to_owned(),
                    "零延迟触底",
                    last,
                    t.emerald,
                    t,
                    cx,
                ));

            if let Some(first_hard) = self.doc.first_hard_split_block() {
                content = content.child(self.jump_card(
                    4,
                    "⚡ 4096B 硬切区".to_owned(),
                    "直达首个超长无换行切块",
                    first_hard,
                    t.amber,
                    t,
                    cx,
                ));
            }

            content = content.child(
                div()
                    .w_full()
                    .min_w_0()
                    .flex_shrink_0()
                    .overflow_hidden()
                    .mt(px(8.0))
                    .px(px(2.0))
                    .py(px(3.0))
                    .text_size(px(10.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(t.text_muted))
                    .child("ENGINE TELEMETRY"),
            );

            let size_str = if stats.file_bytes >= 1024 * 1024 {
                format!("{:.2} MiB", stats.file_bytes as f64 / 1048576.0)
            } else {
                format!("{:.1} KiB", stats.file_bytes as f64 / 1024.0)
            };
            for (k, v) in [
                ("文件大小", size_str),
                ("段落块数", format_commas(block_count)),
                ("4096B 硬切", format_commas(hard)),
                ("大纲标题", format_commas(self.headings.len())),
                ("读取 / 索引", format!("{:.1} / {:.1} ms", stats.mmap_ms, stats.index_ms)),
                ("Rope 构建", format!("{:.1} ms", stats.rope_ms)),
                ("总加载耗时", format!("{:.1} ms", stats.total_ms)),
                (
                    "公式 LRU 池",
                    format!("{} / 1024", typst_engine::cached_count()),
                ),
            ] {
                content = content.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .flex_shrink_0()
                        .overflow_hidden()
                        .h(px(22.0))
                        .px(px(4.0))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(6.0))
                        .text_size(px(11.0))
                        .child(div().flex_shrink_0().text_color(rgb(t.text_muted)).child(k))
                        .child(
                            div()
                                .min_w_0()
                                .overflow_hidden()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(t.text_primary))
                                .child(v),
                        ),
                );
            }
        }

        let list = list.child(content);

        // 统一使用单一稳定相对定位容器 + 悬浮细滚动条，结合首帧估算兜底确保展开目录当帧即刻显现滚动条。
        let (_, view_h) = self.sidebar_viewport_metrics(window);
        let (_, _, show_sb_scrollbar) = self.sidebar_scrollbar_thumb_metrics(view_h);
        let mut sb_body = div()
            .relative()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .w_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(list);

        if show_sb_scrollbar {
            sb_body = sb_body.child(self.sidebar_scrollbar(view_h, t, cx));
        }

        div()
            .w(px(SIDEBAR_WIDTH))
            .flex_shrink_0()
            .h_full()
            .overflow_hidden()
            .flex()
            .flex_col()
            .bg(rgb(t.bg_sidebar))
            .child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .flex_row()
                    .gap(px(3.0))
                    .p(px(3.0))
                    .m(px(10.0))
                    .rounded(px(8.0))
                    .border_1()
                    .border_color(rgb(t.border_hairline))
                    .bg(rgb(t.bg_frame))
                    .child(self.tab_button("文件", 0, t, cx))
                    .child(self.tab_button("大纲", 1, t, cx))
                    .child(self.tab_button("指标", 2, t, cx)),
            )
            .child(sb_body)
            .child(div().flex_shrink_0().h(px(1.0)).w_full().bg(rgb(t.border_hairline)))
            // 底部架构规格卡片
            .child(
                div()
                    .flex_shrink_0()
                    .p(px(10.0))
                    .bg(rgb(t.bg_frame))
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .child(spec_kv("Rope Chunks", format_commas(block_count), t.text_primary, t))
                    .child(spec_kv("Hard Cap", "4,096 Bytes".to_owned(), t.amber, t))
                    .child(spec_kv("FontBook", "OnceLock Static".to_owned(), t.emerald, t))
                    .child(spec_kv(
                        "Pixel Format",
                        format!("BGRA8 · {:.1}x", self.last_scale_factor * 2.0),
                        t.accent_bar,
                        t,
                    )),
            )
    }

    // ------------------------------------------------------------------ 画布、右侧滚动条与多行富文本渲染

    /// 计算主画布在窗口坐标系中的 `(top_y, viewport_height)`，供右侧滚动条点击与拖拽精确映射。
    fn canvas_viewport_metrics(&self, window: &Window) -> (f32, f32) {
        let bounds = self.scroll_handle.base_handle().bounds();
        let measured_h = bounds.size.height.as_f32();
        if measured_h > 40.0 {
            return (bounds.origin.y.as_f32(), measured_h);
        }
        let mut top = MENUBAR_HEIGHT + 1.0;
        if self.toolbar_open && !self.zen_mode {
            top += TOOLBAR_HEIGHT + 1.0;
        }
        if self.search_open {
            top += if self.replace_open { 75.0 } else { 41.0 };
        }
        let bottom = STATUSBAR_HEIGHT + 1.0;
        let win_h = window.viewport_size().height.as_f32();
        let h = (win_h - top - bottom).max(80.0);
        (top, h)
    }

    /// 计算右侧滚动条滑块的 `(thumb_top, thumb_height, scrollable)`。
    fn scrollbar_thumb_metrics(&self, track_h: f32) -> (f32, f32, bool) {
        let base = self.scroll_handle.base_handle();
        let max_y = base.max_offset().y.as_f32().max(0.0);
        let cur_y = (-base.offset().y.as_f32()).clamp(0.0, max_y);
        let pad = 4.0f32;
        let rail_h = (track_h - pad * 2.0).max(28.0);

        let effective_max = if max_y > 0.5 {
            max_y
        } else if self.doc.block_count() <= 2048 {
            let total_h: f32 = self.item_sizes.iter().map(|s| s.height.as_f32()).sum();
            (total_h - track_h).max(0.0)
        } else {
            ((self.doc.block_count() as f32) * 48.0 - track_h).max(0.0)
        };

        if effective_max <= 1.0 {
            return (pad, rail_h, false);
        }

        let content_h = track_h + effective_max;
        let thumb_h = ((track_h / content_h) * rail_h).clamp(36.0, rail_h);
        let ratio = if max_y > 0.5 {
            (cur_y / max_y).clamp(0.0, 1.0)
        } else {
            let v_start = self.visible_window.0.load(Ordering::Relaxed);
            let denom = self.doc.block_count().saturating_sub(1).max(1) as f32;
            (v_start as f32 / denom).clamp(0.0, 1.0)
        };
        let travel = (rail_h - thumb_h).max(0.0);
        (pad + ratio * travel, thumb_h, true)
    }

    /// 按像素增量平滑滚动主画布（供滚动条轨道滚轮转发与 PageUp/PageDown 复用）。
    fn scroll_canvas_by_pixels(&mut self, delta_y: f32) {
        let base = self.scroll_handle.base_handle();
        let max_y = base.max_offset().y.as_f32().max(0.0);
        if max_y > 0.5 {
            let next_y = (base.offset().y.as_f32() + delta_y).clamp(-max_y, 0.0);
            base.set_offset(Point::new(px(0.0), px(next_y)));
        }
    }

    /// 按 `[0.0, 1.0]` 比例将画布滚动到目标位置（支持 50 万块极速拖拽与小文档亚像素平滑定位）。
    fn scroll_canvas_to_ratio(&mut self, ratio: f32) {
        let clamped = ratio.clamp(0.0, 1.0);
        let base = self.scroll_handle.base_handle();
        let max_y = base.max_offset().y.as_f32().max(0.0);
        if max_y > 0.5 {
            base.set_offset(Point::new(px(0.0), px(-(clamped * max_y))));
        } else if self.doc.block_count() > 1 {
            let last = self.doc.block_count() - 1;
            let target = ((clamped * last as f32).round() as usize).min(last);
            let strategy = if clamped >= 0.995 {
                ScrollStrategy::Bottom
            } else {
                ScrollStrategy::Top
            };
            self.scroll_handle.scroll_to_item(target, strategy);
        }
    }

    /// 计算左侧边栏滚动区在窗口坐标系中的 `(top_y, viewport_height)`，供大纲/文件树滚动条拖拽映射。
    fn sidebar_viewport_metrics(&self, window: &Window) -> (f32, f32) {
        let bounds = self.sidebar_scroll.bounds();
        let measured_h = bounds.size.height.as_f32();
        if measured_h > 40.0 {
            return (bounds.origin.y.as_f32(), measured_h);
        }
        let (canvas_top, canvas_h) = self.canvas_viewport_metrics(window);
        let sb_top = canvas_top + 52.0;
        let sb_h = (canvas_h - 148.0).max(80.0);
        (sb_top, sb_h)
    }

    fn estimated_sidebar_content_height(&self) -> f32 {
        estimate_sidebar_tab_content_height(
            self.sidebar_tab,
            self.workspace_folder.is_some(),
            self.folder_entries.len(),
            self.recent_files.len(),
            self.headings.len(),
            self.doc.first_hard_split_block().is_some(),
        )
    }

    fn clamp_sidebar_scroll_offset(&self) {
        let max_y = self.sidebar_scroll.max_offset().y.as_f32().max(0.0);
        let cur = self.sidebar_scroll.offset().y.as_f32();
        let clamped = cur.clamp(-max_y, 0.0);
        if (clamped - cur).abs() > 0.5 {
            self.sidebar_scroll
                .set_offset(Point::new(px(0.0), px(clamped)));
        }
    }

    /// 目录展开/折叠或切页签后在下一帧排版完成后校准侧栏滚动偏移与滑块尺寸。
    fn schedule_sidebar_layout_sync(&self, cx: &mut Context<Self>) {
        let timer = cx.background_executor().timer(Duration::from_millis(16));
        cx.spawn(async move |this, cx| {
            timer.await;
            this.update(cx, |this, cx| {
                this.clamp_sidebar_scroll_offset();
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// 计算左侧边栏滚动条滑块的 `(thumb_top, thumb_height, scrollable)`。
    fn sidebar_scrollbar_thumb_metrics(&self, track_h: f32) -> (f32, f32, bool) {
        let max_y = self.sidebar_scroll.max_offset().y.as_f32().max(0.0);
        let pad = 4.0f32;
        let rail_h = (track_h - pad * 2.0).max(24.0);
        let effective_max = if max_y > 0.5 {
            max_y
        } else {
            (self.estimated_sidebar_content_height() - track_h).max(0.0)
        };
        if effective_max <= 1.0 {
            return (pad, rail_h, false);
        }
        let cur_y = (-self.sidebar_scroll.offset().y.as_f32()).clamp(0.0, effective_max);
        let thumb_h = ((track_h / (track_h + effective_max)) * rail_h).clamp(24.0, rail_h);
        let ratio = (cur_y / effective_max).clamp(0.0, 1.0);
        let travel = (rail_h - thumb_h).max(0.0);
        (pad + ratio * travel, thumb_h, true)
    }

    /// 按像素增量滚动左侧边栏（供侧栏滚动条轨道滚轮转发使用）。
    fn scroll_sidebar_by_pixels(&mut self, delta_y: f32) {
        let max_y = self.sidebar_scroll.max_offset().y.as_f32().max(0.0);
        if max_y > 0.5 {
            let next_y = (self.sidebar_scroll.offset().y.as_f32() + delta_y).clamp(-max_y, 0.0);
            self.sidebar_scroll.set_offset(Point::new(px(0.0), px(next_y)));
        }
    }

    /// 按 `[0.0, 1.0]` 比例将左侧边栏（大纲 / 文件树 / 指标）滚动到目标位置。
    fn scroll_sidebar_to_ratio(&mut self, ratio: f32) {
        let clamped = ratio.clamp(0.0, 1.0);
        let max_y = self.sidebar_scroll.max_offset().y.as_f32().max(0.0);
        if max_y > 0.5 {
            self.sidebar_scroll
                .set_offset(Point::new(px(0.0), px(-(clamped * max_y))));
        }
    }

    fn is_canvas_scrollbar_dragging(&self) -> bool {
        matches!(
            self.scrollbar_drag,
            Some(d) if d.target == ScrollbarTarget::Canvas
        )
    }

    fn is_sidebar_scrollbar_dragging(&self) -> bool {
        matches!(
            self.scrollbar_drag,
            Some(d) if d.target == ScrollbarTarget::Sidebar
        )
    }

    fn is_split_divider_dragging(&self) -> bool {
        matches!(
            self.scrollbar_drag,
            Some(d) if d.target == ScrollbarTarget::SplitDivider
        )
    }

    fn is_drag_selecting(&self) -> bool {
        self.drag_select.is_some_and(|d| d.promoted)
    }

    fn clear_drag_select(&mut self) {
        self.drag_select = None;
        self.drag_select_flag.set(false);
        self.drag_select_gen = self.drag_select_gen.wrapping_add(1);
    }

    fn clear_canvas_selection(&mut self) {
        self.canvas_selection = None;
        self.clear_drag_select();
    }

    fn should_suppress_click_activate(&self) -> bool {
        self.suppress_click_activate_until
            .is_some_and(|until| Instant::now() < until)
    }

    fn start_drag_select(
        &mut self,
        anchor: CanvasSelectionPoint,
        source_pane: bool,
        mx: f32,
        my: f32,
        deferred_source_multi: bool,
    ) {
        self.drag_select_gen = self.drag_select_gen.wrapping_add(1);
        let generation = self.drag_select_gen;
        let now = Instant::now();
        self.drag_select = Some(DragSelectState {
            anchor,
            source_pane,
            start_x: mx,
            start_y: my,
            last_x: mx,
            last_y: my,
            promoted: false,
            deferred_source_multi,
            last_notify: now,
            last_autoscroll: now,
            trailing_scheduled: false,
            generation,
        });
        self.drag_select_flag.set(true);
    }

    fn request_coalesced_select_notify(&mut self, cx: &mut Context<Self>) {
        let Some(drag) = self.drag_select.as_mut() else {
            return;
        };
        const SELECT_FRAME_INTERVAL: Duration = Duration::from_millis(8);
        let now = Instant::now();
        let elapsed = now.saturating_duration_since(drag.last_notify);
        if elapsed >= SELECT_FRAME_INTERVAL {
            drag.last_notify = now;
            drag.trailing_scheduled = false;
            cx.notify();
            return;
        }
        if drag.trailing_scheduled {
            return;
        }
        drag.trailing_scheduled = true;
        let generation = drag.generation;
        let delay = SELECT_FRAME_INTERVAL - elapsed;
        let executor = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            executor.timer(delay).await;
            this.update(cx, |this, cx| {
                let Some(d) = this.drag_select.as_mut() else {
                    return;
                };
                if d.generation != generation || !d.trailing_scheduled {
                    return;
                }
                d.trailing_scheduled = false;
                d.last_notify = Instant::now();
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn block_selection_byte_range(
        &self,
        ix: usize,
        source_pane: bool,
        text: &str,
    ) -> Option<Range<usize>> {
        let sel = self.canvas_selection?;
        if sel.source_pane != source_pane || sel.is_empty() {
            return None;
        }
        let (start, end) = sel.ordered();
        if ix < start.block_ix || ix > end.block_ix {
            return None;
        }
        let len = text.len();
        let s = if ix == start.block_ix {
            formatting::clamp_char_boundary(text, start.offset.min(len))
        } else {
            0
        };
        let e = if ix == end.block_ix {
            formatting::clamp_char_boundary(text, end.offset.min(len))
        } else {
            len
        };
        (s < e).then_some(s..e)
    }

    fn is_block_in_canvas_selection(&self, ix: usize, source_pane: bool) -> bool {
        let Some(sel) = self.canvas_selection else {
            return false;
        };
        if sel.source_pane != source_pane || sel.is_empty() {
            return false;
        }
        let (start, end) = sel.ordered();
        ix >= start.block_ix && ix <= end.block_ix
    }

    fn block_plain_text_for_selection(&mut self, ix: usize, source_pane: bool) -> String {
        if ix >= self.doc.block_count() {
            return String::new();
        }
        if source_pane {
            return self.doc.edit_text(ix);
        }
        let is_code_chunk = self.doc.code_chunks.get(ix).copied().unwrap_or(false);
        let is_hard_split = self.doc.hard_splits.get(ix).copied().unwrap_or(false)
            && !is_code_chunk
            && markdown::is_unbroken_hard_chunk(self.doc.block_text(ix).as_bytes());
        if is_hard_split {
            return truncate(&self.doc.row_text(ix), 190);
        }
        let block = self.rich_block_for(ix);
        collect_rich_block_plain_text(&block)
    }

    fn map_pointer_to_block_offset(
        &mut self,
        ix: usize,
        source_pane: bool,
        mx: f32,
        my: f32,
        box_x: f32,
        box_y: f32,
        box_w: f32,
        box_h: f32,
    ) -> usize {
        if ix >= self.doc.block_count() {
            return 0;
        }
        if source_pane {
            let text = self.doc.edit_text(ix);
            if text.is_empty() {
                return 0;
            }
            if my < box_y {
                return 0;
            }
            if my > box_y + box_h {
                return text.len();
            }
            let (font_px, line_h, pad_x, pad_top, avail_w) = if self.view_mode == ViewMode::Source {
                let (fp, lh) = self.source_metrics();
                (fp, lh, 12.0, 3.0, (box_w - 24.0).max(60.0))
            } else {
                (12.5, 19.0, 56.0, 10.0, (box_w - 66.0).max(60.0))
            };
            let local_x = (mx - box_x - pad_x).max(0.0);
            let local_y = (my - box_y - pad_top).max(0.0);
            let vlines = Self::source_visual_lines(&text, avail_w, font_px);
            if local_y >= (vlines.len() as f32) * line_h {
                return text.len();
            }
            let row_idx = ((local_y / line_h.max(1.0)).floor() as usize)
                .min(vlines.len().saturating_sub(1));
            return Self::byte_offset_at_visual_x(&text, vlines[row_idx].clone(), local_x, font_px);
        }

        let is_code_chunk = self.doc.code_chunks.get(ix).copied().unwrap_or(false);
        let is_hard_split = self.doc.hard_splits.get(ix).copied().unwrap_or(false)
            && !is_code_chunk
            && markdown::is_unbroken_hard_chunk(self.doc.block_text(ix).as_bytes());
        if is_hard_split {
            let snippet = truncate(&self.doc.row_text(ix), 190);
            if my < box_y {
                return 0;
            }
            if my > box_y + box_h {
                return snippet.len();
            }
            let frac = ((mx - box_x - 20.0) / (box_w - 40.0).max(20.0)).clamp(0.0, 1.0);
            return formatting::clamp_char_boundary(
                &snippet,
                ((snippet.len() as f32) * frac) as usize,
            );
        }

        let block = self.rich_block_for(ix);
        let plain = collect_rich_block_plain_text(&block);
        if plain.is_empty() {
            return 0;
        }
        if my < box_y {
            return 0;
        }
        if my > box_y + box_h {
            return plain.len();
        }

        let tm = self.settings.typography_metrics();
        let pad_v = (tm.paragraph_gap * 0.5 + 3.0).clamp(2.0, 20.0);

        // 单一表格块：按行列网格精准映射指针到单元格内字节偏移，避免把横向多列误当纵向行。
        if block.nodes.len() == 1 {
            if let Some(RichNode::Table { headers, rows }) = block.nodes.first() {
                let col_count = headers
                    .len()
                    .max(rows.iter().map(|r| r.len()).max().unwrap_or(0))
                    .max(1);
                let total_rows = (rows.len() + usize::from(!headers.is_empty())).max(1);
                let body_top = box_y + pad_v + 29.0;
                let body_h = (box_h - pad_v * 2.0 - 29.0).max(24.0);
                let row_idx = (((my - body_top) / body_h).clamp(0.0, 0.9999) * total_rows as f32)
                    .floor() as usize;
                let row_idx = row_idx.min(total_rows - 1);
                let table_w = (box_w - 24.0).max(60.0);
                let col_w = (table_w / col_count as f32).max(24.0);
                let rel_x = (mx - box_x - 12.0).clamp(0.0, table_w);
                let col_idx = ((rel_x / col_w).floor() as usize).min(col_count - 1);
                let cell_local_x = (rel_x - col_idx as f32 * col_w - 10.0).max(0.0);
                let (tbl_sz, _) = tm.table_metrics();

                let mut line_start = 0usize;
                for (ri, line) in plain.split('\n').enumerate() {
                    if ri == row_idx {
                        let mut cell_start = line_start;
                        for (ci, cell_str) in line.split('\t').enumerate() {
                            if ci == col_idx {
                                let cell_end = cell_start + cell_str.len();
                                return Self::byte_offset_at_visual_x(
                                    &plain,
                                    cell_start..cell_end,
                                    cell_local_x,
                                    tbl_sz,
                                );
                            }
                            cell_start += cell_str.len() + 1;
                        }
                        return line_start + line.len();
                    }
                    line_start += line.len() + 1;
                }
                return plain.len();
            }
        }

        let (font_px, line_h, pad_x, pad_top) = match block.nodes.first() {
            Some(RichNode::Heading { level, .. }) if block.nodes.len() == 1 => {
                let (sz, lh) = tm.heading_metrics(*level);
                (sz, lh, 12.0, pad_v)
            }
            Some(RichNode::CodeBlock { .. }) if block.nodes.len() == 1 => {
                (12.0, 18.5, 24.0, pad_v + 38.0)
            }
            Some(RichNode::Quote { .. }) if block.nodes.len() == 1 => {
                let (sz, lh) = tm.quote_metrics();
                (sz, lh, 35.0, pad_v + 8.0)
            }
            Some(RichNode::List { .. }) if block.nodes.len() == 1 => {
                let (sz, lh) = tm.list_metrics();
                (sz, lh, 34.0, pad_v)
            }
            _ => (tm.body_size(), tm.body_line_h(), 12.0, pad_v),
        };

        let avail_w = (box_w - pad_x - 12.0).max(60.0);
        let local_x = (mx - box_x - pad_x).max(0.0);
        let local_y = (my - box_y - pad_top).max(0.0);
        let vlines = Self::source_visual_lines(&plain, avail_w, font_px);
        if local_y >= (vlines.len() as f32) * line_h {
            return plain.len();
        }
        let row_idx = ((local_y / line_h.max(1.0)).floor() as usize)
            .min(vlines.len().saturating_sub(1));
        Self::byte_offset_at_visual_x(&plain, vlines[row_idx].clone(), local_x, font_px)
    }

    fn resolve_pointer_to_selection_point(
        &mut self,
        source_pane: bool,
        mx: f32,
        my: f32,
    ) -> Option<CanvasSelectionPoint> {
        let boxes: Vec<RowHitBox> = self
            .visible_row_bounds
            .borrow()
            .iter()
            .copied()
            .filter(|b| b.source_pane == source_pane)
            .collect();
        if boxes.is_empty() {
            return None;
        }
        // 1) 直接命中某行垂直区间
        if let Some(hit) = boxes.iter().find(|b| my >= b.y && my <= b.y + b.h) {
            let off = self.map_pointer_to_block_offset(
                hit.ix,
                source_pane,
                mx,
                my,
                hit.x,
                hit.y,
                hit.w,
                hit.h,
            );
            return Some(CanvasSelectionPoint {
                block_ix: hit.ix,
                offset: off,
            });
        }
        // 2) 越出视口上边界 -> 锁定最上方可见块开头；越出下边界 -> 锁定最下方可见块末尾
        let top = boxes
            .iter()
            .copied()
            .min_by(|a, b| a.y.total_cmp(&b.y))?;
        let bot = boxes
            .iter()
            .copied()
            .max_by(|a, b| (a.y + a.h).total_cmp(&(b.y + b.h)))?;
        if my < top.y {
            return Some(CanvasSelectionPoint {
                block_ix: top.ix,
                offset: 0,
            });
        }
        if my > bot.y + bot.h {
            let end_len = self.block_plain_text_for_selection(bot.ix, source_pane).len();
            return Some(CanvasSelectionPoint {
                block_ix: bot.ix,
                offset: end_len,
            });
        }
        // 3) 落在相邻行极小缝隙内 -> 选距离最近的一行
        let nearest = boxes.iter().copied().min_by(|a, b| {
            let da = if my < a.y {
                a.y - my
            } else {
                (my - (a.y + a.h)).max(0.0)
            };
            let db = if my < b.y {
                b.y - my
            } else {
                (my - (b.y + b.h)).max(0.0)
            };
            da.total_cmp(&db)
        })?;
        let off = self.map_pointer_to_block_offset(
            nearest.ix,
            source_pane,
            mx,
            my,
            nearest.x,
            nearest.y,
            nearest.w,
            nearest.h,
        );
        Some(CanvasSelectionPoint {
            block_ix: nearest.ix,
            offset: off,
        })
    }

    fn selected_plain_text(&mut self) -> Option<String> {
        let sel = self.canvas_selection?;
        if sel.is_empty() || self.doc.block_count() == 0 {
            return None;
        }
        let (start, end) = sel.ordered();
        let last_valid = self.doc.block_count() - 1;
        let s_ix = start.block_ix.min(last_valid);
        let e_ix = end.block_ix.min(last_valid);
        if s_ix > e_ix {
            return None;
        }
        if s_ix == 0 && e_ix == last_valid && self.doc.block_count() > 512 {
            return Some(self.doc.full_text());
        }
        let use_raw_fast = e_ix - s_ix > 512;
        let mut parts = Vec::with_capacity((e_ix - s_ix + 1).min(1024));
        for ix in s_ix..=e_ix {
            let text = if use_raw_fast || sel.source_pane {
                self.doc.edit_text(ix)
            } else {
                self.block_plain_text_for_selection(ix, false)
            };
            let s = if ix == s_ix {
                formatting::clamp_char_boundary(&text, start.offset.min(text.len()))
            } else {
                0
            };
            let e = if ix == e_ix {
                formatting::clamp_char_boundary(&text, end.offset.min(text.len()))
            } else {
                text.len()
            };
            if s <= e {
                parts.push(text[s..e].to_owned());
            }
        }
        Some(parts.join("\n\n"))
    }

    fn selected_markdown_text(&self) -> Option<String> {
        let sel = self.canvas_selection?;
        if sel.is_empty() || self.doc.block_count() == 0 {
            return None;
        }
        let (start, end) = sel.ordered();
        let last_valid = self.doc.block_count() - 1;
        let s_ix = start.block_ix.min(last_valid);
        let e_ix = end.block_ix.min(last_valid);
        if s_ix > e_ix {
            return None;
        }
        if s_ix == 0 && e_ix == last_valid && self.doc.block_count() > 512 {
            return Some(self.doc.full_text());
        }
        let mut parts = Vec::with_capacity((e_ix - s_ix + 1).min(1024));
        for ix in s_ix..=e_ix {
            let text = self.doc.edit_text(ix);
            if sel.source_pane {
                let s = if ix == s_ix {
                    formatting::clamp_char_boundary(&text, start.offset.min(text.len()))
                } else {
                    0
                };
                let e = if ix == e_ix {
                    formatting::clamp_char_boundary(&text, end.offset.min(text.len()))
                } else {
                    text.len()
                };
                if s <= e {
                    parts.push(text[s..e].to_owned());
                }
            } else {
                parts.push(text);
            }
        }
        Some(parts.join("\n\n"))
    }

    fn copy_canvas_selection(&mut self, as_markdown: bool, cx: &mut Context<Self>) -> bool {
        let payload = if as_markdown {
            self.selected_markdown_text()
        } else {
            self.selected_plain_text()
        };
        let Some(text) = payload else {
            return false;
        };
        if text.is_empty() {
            return false;
        }
        let chars = text.chars().count();
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        let label = if as_markdown { "Markdown 源码" } else { "选中文本" };
        self.show_toast(
            format!("✓ 已复制{}（{} 字）", label, format_commas(chars)),
            false,
        );
        cx.notify();
        true
    }

    fn delete_canvas_selection(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(sel) = self.canvas_selection else {
            return false;
        };
        if sel.is_empty() || self.doc.block_count() == 0 {
            self.clear_canvas_selection();
            cx.notify();
            return false;
        }
        let (start, end) = sel.ordered();
        let last_valid = self.doc.block_count() - 1;
        let s_ix = start.block_ix.min(last_valid);
        let e_ix = end.block_ix.min(last_valid);
        if s_ix > e_ix {
            self.clear_canvas_selection();
            cx.notify();
            return false;
        }

        if s_ix == e_ix {
            let raw_full = self.doc.block_text(s_ix);
            let body = raw_full.trim_end_matches(&['\n', '\r'][..]);
            let sep = &raw_full[body.len()..];
            if sel.source_pane {
                let s = formatting::clamp_char_boundary(body, start.offset.min(body.len()));
                let e = formatting::clamp_char_boundary(body, end.offset.min(body.len()));
                if s == 0 && e >= body.len() {
                    let before_count = self.doc.block_count();
                    let maybe_h = text_may_contain_heading(&raw_full);
                    if let Some(edit) = self.doc.delete_block(s_ix) {
                        let del_ix = if before_count <= 1 { 0 } else { s_ix };
                        self.splice_heights(del_ix, 1, edit.new_blocks);
                        self.parsed_cache.clear();
                        self.refresh_headings_after_edit(
                            del_ix,
                            1,
                            edit.new_blocks,
                            maybe_h || before_count <= 1,
                        );
                    }
                } else if s < e {
                    let mut updated = String::with_capacity(body.len() - (e - s) + sep.len());
                    updated.push_str(&body[..s]);
                    updated.push_str(&body[e..]);
                    if sep.is_empty() {
                        updated.push_str("\n\n");
                    } else {
                        updated.push_str(sep);
                    }
                    let maybe_h =
                        text_may_contain_heading(&raw_full) || text_may_contain_heading(&updated);
                    if let Some(edit) = self.doc.replace_block(s_ix, &updated) {
                        self.splice_heights(s_ix, 1, edit.new_blocks);
                        self.parsed_cache.clear();
                        self.refresh_headings_after_edit(s_ix, 1, edit.new_blocks, maybe_h);
                    }
                }
            } else {
                let plain = self.block_plain_text_for_selection(s_ix, false);
                let s = formatting::clamp_char_boundary(&plain, start.offset.min(plain.len()));
                let e = formatting::clamp_char_boundary(&plain, end.offset.min(plain.len()));
                if s == 0 && e >= plain.len() {
                    let before_count = self.doc.block_count();
                    let maybe_h = text_may_contain_heading(&raw_full);
                    if let Some(edit) = self.doc.delete_block(s_ix) {
                        let del_ix = if before_count <= 1 { 0 } else { s_ix };
                        self.splice_heights(del_ix, 1, edit.new_blocks);
                        self.parsed_cache.clear();
                        self.refresh_headings_after_edit(
                            del_ix,
                            1,
                            edit.new_blocks,
                            maybe_h || before_count <= 1,
                        );
                    }
                } else if s < e {
                    let needle = &plain[s..e];
                    if let Some(pos) = body.find(needle) {
                        let mut updated =
                            String::with_capacity(body.len() - needle.len() + sep.len());
                        updated.push_str(&body[..pos]);
                        updated.push_str(&body[pos + needle.len()..]);
                        if sep.is_empty() {
                            updated.push_str("\n\n");
                        } else {
                            updated.push_str(sep);
                        }
                        let maybe_h = text_may_contain_heading(&raw_full)
                            || text_may_contain_heading(&updated);
                        if let Some(edit) = self.doc.replace_block(s_ix, &updated) {
                            self.splice_heights(s_ix, 1, edit.new_blocks);
                            self.parsed_cache.clear();
                            self.refresh_headings_after_edit(s_ix, 1, edit.new_blocks, maybe_h);
                        }
                    } else {
                        self.show_toast("请单击进入编辑态修改含格式化标记的局部文字", false);
                        self.clear_canvas_selection();
                        cx.notify();
                        return false;
                    }
                }
            }
        } else {
            let count = e_ix - s_ix + 1;
            let before_count = self.doc.block_count();
            if let Some(edit) = self.doc.delete_block_range(s_ix, e_ix) {
                let del_ix = if count >= before_count { 0 } else { s_ix };
                let old_span = if count >= before_count {
                    before_count
                } else {
                    count
                };
                self.splice_heights(del_ix, old_span, edit.new_blocks);
                self.parsed_cache.clear();
                self.refresh_headings_after_edit(del_ix, old_span, edit.new_blocks, true);
            }
        }

        self.clear_canvas_selection();
        self.selected_block = Some(s_ix.min(self.doc.block_count().saturating_sub(1)));
        self.show_toast("已删除选中内容（按 Ctrl/Cmd+Z 可撤销）", false);
        self.focus_handle.focus(window, cx);
        cx.notify();
        true
    }

    fn select_all_blocks(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let count = self.doc.block_count();
        if count == 0 {
            return;
        }
        let source_pane = self.view_mode == ViewMode::Source;
        let last_ix = count - 1;
        let last_len = self.block_plain_text_for_selection(last_ix, source_pane).len();
        self.clear_drag_select();
        self.canvas_selection = Some(CanvasSelection {
            anchor: CanvasSelectionPoint {
                block_ix: 0,
                offset: 0,
            },
            focus: CanvasSelectionPoint {
                block_ix: last_ix,
                offset: last_len,
            },
            source_pane,
        });
        self.selected_block = Some(0);
        self.show_toast(
            format!(
                "已全选全部 {} 个区块（Ctrl+C 复制 / Esc 取消）",
                format_commas(count)
            ),
            false,
        );
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    fn selection_summary_label(&self) -> Option<String> {
        let sel = self.canvas_selection?;
        if sel.is_empty() || self.doc.block_count() == 0 {
            return None;
        }
        let (start, end) = sel.ordered();
        let last_valid = self.doc.block_count() - 1;
        let s_ix = start.block_ix.min(last_valid);
        let e_ix = end.block_ix.min(last_valid);
        let blocks = e_ix.saturating_sub(s_ix) + 1;
        if blocks == 1 {
            let text = if sel.source_pane {
                self.doc.edit_text(s_ix)
            } else if let Some(cached) = self.parsed_cache.peek(&(s_ix, self.doc.revision)) {
                collect_rich_block_plain_text(cached)
            } else {
                let parsed = markdown::parse_rich_block(&self.doc.block_text(s_ix));
                collect_rich_block_plain_text(&parsed)
            };
            let s = formatting::clamp_char_boundary(&text, start.offset.min(text.len()));
            let e = formatting::clamp_char_boundary(&text, end.offset.min(text.len()));
            let chars = text[s..e.max(s)].chars().count();
            Some(format!("已选中 {} 字", format_commas(chars)))
        } else {
            Some(format!("已跨选 {} 个区块", format_commas(blocks)))
        }
    }

    /// 拖拽选中文本或跨块选区后的悬浮快捷操作条（复制纯文本 / 复制 Markdown / 删除 / 取消）。
    fn selection_floating_bar(&self, t: Theme, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.is_drag_selecting() {
            return None;
        }
        let summary = self.selection_summary_label()?;
        Some(
            div()
                .id("canvas-selection-bar")
                .absolute()
                .top(px(10.0))
                .right(px(18.0))
                .px(px(10.0))
                .py(px(5.0))
                .rounded(px(8.0))
                .border_1()
                .border_color(rgb(t.accent))
                .bg(rgb(t.bg_elevated))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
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
                        .text_size(px(10.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(t.accent_bar))
                        .child(summary),
                )
                .child(div().w(px(1.0)).h(px(12.0)).bg(rgb(t.border_subtle)))
                .child(
                    div()
                        .id("sel-copy-plain")
                        .px(px(7.0))
                        .py(px(2.0))
                        .rounded(px(4.0))
                        .bg(rgb(t.accent_soft_bg))
                        .text_size(px(10.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(t.accent_bar))
                        .cursor_pointer()
                        .hover(move |s| s.bg(rgb(t.bg_hover)))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|_this, _ev: &MouseDownEvent, _window, cx| {
                                cx.stop_propagation();
                            }),
                        )
                        .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                            cx.stop_propagation();
                            this.copy_canvas_selection(false, cx);
                        }))
                        .child("复制 (Ctrl+C)"),
                )
                .child(
                    div()
                        .id("sel-copy-md")
                        .px(px(7.0))
                        .py(px(2.0))
                        .rounded(px(4.0))
                        .bg(rgb(t.bg_code_card))
                        .border_1()
                        .border_color(rgb(t.border_hairline))
                        .text_size(px(10.0))
                        .text_color(rgb(t.text_secondary))
                        .cursor_pointer()
                        .hover(move |s| s.bg(rgb(t.bg_hover)))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|_this, _ev: &MouseDownEvent, _window, cx| {
                                cx.stop_propagation();
                            }),
                        )
                        .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                            cx.stop_propagation();
                            this.copy_canvas_selection(true, cx);
                        }))
                        .child("复制 Markdown"),
                )
                .child(
                    div()
                        .id("sel-delete")
                        .px(px(7.0))
                        .py(px(2.0))
                        .rounded(px(4.0))
                        .bg(rgb(t.danger_bg))
                        .text_size(px(10.0))
                        .text_color(rgb(t.danger))
                        .cursor_pointer()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|_this, _ev: &MouseDownEvent, _window, cx| {
                                cx.stop_propagation();
                            }),
                        )
                        .on_click(cx.listener(|this, _ev: &ClickEvent, window, cx| {
                            cx.stop_propagation();
                            this.delete_canvas_selection(window, cx);
                        }))
                        .child("删除"),
                )
                .child(
                    div()
                        .id("sel-cancel")
                        .px(px(5.0))
                        .py(px(2.0))
                        .rounded(px(4.0))
                        .text_size(px(10.5))
                        .text_color(rgb(t.text_muted))
                        .cursor_pointer()
                        .hover(move |s| s.bg(rgb(t.bg_hover)))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|_this, _ev: &MouseDownEvent, _window, cx| {
                                cx.stop_propagation();
                            }),
                        )
                        .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                            cx.stop_propagation();
                            this.clear_canvas_selection();
                            cx.notify();
                        }))
                        .child("✕"),
                )
                .into_any_element(),
        )
    }

    /// 双栏模式可拖拽中间分栏线（贯穿整个画布高度，支持悬停高亮、实时比例气泡、双击重置 50:50）。
    fn split_pane_resizer(
        &self,
        divider_left: f32,
        t: Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let dragging = self.is_split_divider_dragging();
        let active = dragging || self.split_divider_hovered;
        let line_w = if active { 2.0 } else { 1.0 };
        let line_color = if dragging {
            t.accent
        } else if self.split_divider_hovered {
            t.accent_bar
        } else {
            t.border_hairline
        };
        let grip_color = if dragging {
            t.accent
        } else if self.split_divider_hovered {
            t.accent_bar
        } else {
            t.border_subtle
        };
        let left_pct = (self.split_ratio * 100.0).round() as u32;
        let right_pct = 100u32.saturating_sub(left_pct);

        let mut rail = div()
            .id("split-pane-resizer")
            .absolute()
            .top_0()
            .bottom_0()
            .left(px(divider_left))
            .w(px(12.0))
            .flex()
            .items_center()
            .justify_center()
            .cursor_col_resize()
            .on_hover(cx.listener(|this, hovered: &bool, _window, cx| {
                if this.split_divider_hovered != *hovered {
                    this.split_divider_hovered = *hovered;
                    cx.notify();
                }
            }))
            .on_click(cx.listener(|this, ev: &ClickEvent, window, cx| {
                cx.stop_propagation();
                if ev.click_count() >= 2 {
                    this.split_ratio = 0.50;
                    let (_, left_w, right_w, _, _) = this.split_pane_metrics(window);
                    this.last_split_left_w = left_w;
                    this.last_preview_content_w = (right_w - 26.0).max(120.0);
                    this.rebuild_all_heights();
                    this.show_toast("✓ 双栏宽度已重置为 50% : 50%", false);
                    cx.notify();
                }
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, ev: &MouseDownEvent, _window, cx| {
                    cx.stop_propagation();
                    this.open_menu = None;
                    let mx = ev.position.x.as_f32();
                    let my = ev.position.y.as_f32();
                    this.scrollbar_drag_gen = this.scrollbar_drag_gen.wrapping_add(1);
                    let generation = this.scrollbar_drag_gen;
                    this.set_scrollbar_drag(ScrollbarDragState {
                        target: ScrollbarTarget::SplitDivider,
                        grab_ratio: 0.0,
                        last_x: mx,
                        last_y: my,
                        last_notify: Instant::now(),
                        trailing_scheduled: false,
                        generation,
                    });
                    cx.notify();
                }),
            )
            // 连续垂直分隔线
            .child(div().w(px(line_w)).h_full().bg(rgb(line_color)))
            // 居中圆角抓握条
            .child(
                div()
                    .absolute()
                    .w(px(if active { 4.5 } else { 3.0 }))
                    .h(px(if active { 44.0 } else { 32.0 }))
                    .rounded(px(3.0))
                    .bg(rgb(grip_color)),
            );

        if dragging {
            rail = rail.child(
                div()
                    .absolute()
                    .top(px(14.0))
                    .px(px(8.0))
                    .py(px(2.5))
                    .rounded(px(10.0))
                    .bg(rgb(t.accent))
                    .text_size(px(10.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(0xFFFF_FFFF))
                    .whitespace_nowrap()
                    .child(format!("{left_pct}% : {right_pct}%")),
            );
        }

        rail
    }

    /// 左侧边栏可交互拖拽滚动条：支持悬停加宽、轨道点击直达、滚轮转发与 Capture 级跨区拖拽。
    fn sidebar_scrollbar(&self, track_h: f32, t: Theme, cx: &mut Context<Self>) -> impl IntoElement {
        let (thumb_top, thumb_h, _scrollable) = self.sidebar_scrollbar_thumb_metrics(track_h);
        let dragging = self.is_sidebar_scrollbar_dragging();
        let active = dragging || self.sidebar_scrollbar_hovered;
        let thumb_w = if active { 7.0 } else { 4.5 };
        let thumb_right = if active { 2.5 } else { 3.5 };
        let thumb_color = if dragging {
            t.accent
        } else if self.sidebar_scrollbar_hovered {
            t.text_secondary
        } else {
            t.text_muted
        };

        div()
            .id("sidebar-scrollbar-rail")
            .absolute()
            .top_0()
            .right(px(0.0))
            .w(px(12.0))
            .h_full()
            .overflow_hidden()
            .cursor_pointer()
            .on_hover(cx.listener(|this, hovered: &bool, _window, cx| {
                if this.sidebar_scrollbar_hovered != *hovered {
                    this.sidebar_scrollbar_hovered = *hovered;
                    cx.notify();
                }
            }))
            .on_scroll(cx.listener(|this, ev: &ScrollEvent, _window, cx| {
                let delta = ev.delta.pixel_delta(px(24.0));
                this.scroll_sidebar_by_pixels(delta.y.as_f32());
                cx.notify();
            }))
            .on_click(cx.listener(|_this, _ev: &ClickEvent, _window, cx| {
                cx.stop_propagation();
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, ev: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    this.open_menu = None;
                    let (sb_top, live_track_h) = this.sidebar_viewport_metrics(window);
                    let (thumb_top, thumb_h, scrollable) =
                        this.sidebar_scrollbar_thumb_metrics(live_track_h);
                    if !scrollable {
                        cx.notify();
                        return;
                    }
                    let mx = ev.position.x.as_f32();
                    let my = ev.position.y.as_f32();
                    let local_y = (my - sb_top).clamp(0.0, live_track_h);
                    this.scrollbar_drag_gen = this.scrollbar_drag_gen.wrapping_add(1);
                    let generation = this.scrollbar_drag_gen;

                    let grab_ratio =
                        if local_y >= thumb_top - 2.0 && local_y <= thumb_top + thumb_h + 2.0 {
                            ((local_y - thumb_top) / thumb_h.max(1.0)).clamp(0.0, 1.0)
                        } else {
                            let rail_h = (live_track_h - 8.0).max(24.0);
                            let grab = thumb_h * 0.5;
                            let travel = (rail_h - thumb_h).max(1.0);
                            let ratio = (local_y - 4.0 - grab) / travel;
                            this.scroll_sidebar_to_ratio(ratio);
                            0.5
                        };

                    this.set_scrollbar_drag(ScrollbarDragState {
                        target: ScrollbarTarget::Sidebar,
                        grab_ratio,
                        last_x: mx,
                        last_y: my,
                        last_notify: Instant::now(),
                        trailing_scheduled: false,
                        generation,
                    });
                    cx.notify();
                }),
            )
            .child(
                div()
                    .absolute()
                    .top(px(thumb_top))
                    .right(px(thumb_right))
                    .w(px(thumb_w))
                    .h(px(thumb_h))
                    .rounded(px(thumb_w * 0.5))
                    .bg(rgb(thumb_color)),
            )
    }

    /// 设置滚动条活跃拖拽状态并同步零开销主线程标志。
    fn set_scrollbar_drag(&mut self, state: ScrollbarDragState) {
        self.scrollbar_drag = Some(state);
        self.scrollbar_dragging_flag.set(true);
    }

    /// 结束滚动条拖拽并递增代数使过期尾部对齐定时器自动失效。
    fn clear_scrollbar_drag(&mut self) {
        self.scrollbar_drag = None;
        self.scrollbar_dragging_flag.set(false);
        self.scrollbar_drag_gen = self.scrollbar_drag_gen.wrapping_add(1);
    }

    /// 按 8ms (125Hz) 合并高回报率鼠标拖拽的 `cx.notify()`，并挂载代际保护尾部对齐定时器，
    /// 确保 1000Hz 鼠标绝不洪泛主线程且停手瞬间 0 延迟落在精确最终位置。
    fn request_coalesced_drag_notify(&mut self, cx: &mut Context<Self>) {
        let Some(drag) = self.scrollbar_drag.as_mut() else {
            return;
        };
        const DRAG_FRAME_INTERVAL: Duration = Duration::from_millis(8);
        let now = Instant::now();
        let elapsed = now.saturating_duration_since(drag.last_notify);
        if elapsed >= DRAG_FRAME_INTERVAL {
            drag.last_notify = now;
            drag.trailing_scheduled = false;
            cx.notify();
            return;
        }
        if drag.trailing_scheduled {
            return;
        }
        drag.trailing_scheduled = true;
        let generation = drag.generation;
        let delay = DRAG_FRAME_INTERVAL - elapsed;
        let executor = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            executor.timer(delay).await;
            this.update(cx, |this, cx| {
                let Some(d) = this.scrollbar_drag.as_mut() else {
                    return;
                };
                if d.generation != generation || !d.trailing_scheduled {
                    return;
                }
                d.trailing_scheduled = false;
                d.last_notify = Instant::now();
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// 窗口 Capture 级拖拽监听：统一承接滚动条、双栏分栏线与全模式跨块划词选区拖拽，
    /// 不受 `hitbox.is_hovered(window)` 限制，指针移出边界依然 100% 持续跟手；
    /// 同时过滤 GPUI 重绘合成的 0 位移 `!ev.dragging()` 假事件，彻底消灭中途卡死。
    fn scrollbar_drag_capture(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let entity_down = cx.entity();
        let entity_move = cx.entity();
        let entity_up = cx.entity();
        let src_active_down = self.source_active_flag.clone();
        let flag_move = self.scrollbar_dragging_flag.clone();
        let flag_up = self.scrollbar_dragging_flag.clone();
        let sel_move = self.drag_select_flag.clone();
        let sel_up = self.drag_select_flag.clone();

        div()
            .absolute()
            .top_0()
            .left_0()
            .w(px(0.0))
            .h(px(0.0))
            .child(gpui_kit::canvas(
                |_, _, _| (),
                move |_, (), window, _cx| {
                    // 纯源码激活编辑态的零开销按压探针：允许 Textarea 原生处理单块内划词，
                    // 同时武装延迟跨块升级，一旦拖拽越出当前块边界立即接管为流畅跨块选区。
                    window.on_mouse_event({
                        let entity = entity_down.clone();
                        let src_active = src_active_down.clone();
                        move |ev: &MouseDownEvent, phase, _window, cx| {
                            if !phase.capture()
                                || ev.button != MouseButton::Left
                                || !src_active.get()
                            {
                                return;
                            }
                            entity.update(cx, |this, _cx| {
                                if this.view_mode != ViewMode::Source
                                    || this.open_menu.is_some()
                                    || this.settings_open
                                    || this.help_open
                                    || this.about_open
                                    || this.formula_modal.is_some()
                                    || this.image_modal.is_some()
                                    || this.scrollbar_drag.is_some()
                                {
                                    return;
                                }
                                let Some(active_ix) = this.active_block else {
                                    return;
                                };
                                let mx = ev.position.x.as_f32();
                                let my = ev.position.y.as_f32();
                                let hit = this
                                    .visible_row_bounds
                                    .borrow()
                                    .iter()
                                    .copied()
                                    .find(|b| {
                                        b.source_pane
                                            && b.ix == active_ix
                                            && mx >= b.x
                                            && mx <= b.x + b.w
                                            && my >= b.y
                                            && my <= b.y + b.h
                                    });
                                if let Some(b) = hit {
                                    let off = this.map_pointer_to_block_offset(
                                        active_ix, true, mx, my, b.x, b.y, b.w, b.h,
                                    );
                                    this.start_drag_select(
                                        CanvasSelectionPoint {
                                            block_ix: active_ix,
                                            offset: off,
                                        },
                                        true,
                                        mx,
                                        my,
                                        true,
                                    );
                                }
                            });
                        }
                    });

                    window.on_mouse_event({
                        let entity = entity_move.clone();
                        let dragging_flag = flag_move.clone();
                        let select_flag = sel_move.clone();
                        move |ev: &MouseMoveEvent, phase, window, cx| {
                            if !phase.capture() || (!dragging_flag.get() && !select_flag.get()) {
                                return;
                            }
                            let should_stop = entity.update(cx, |this, cx| {
                                // A) 滚动条与双栏分栏线拖拽（优先）
                                if let Some(mut drag) = this.scrollbar_drag {
                                    if drag.target == ScrollbarTarget::Sidebar
                                        && (!this.sidebar_open || this.zen_mode)
                                    {
                                        this.clear_scrollbar_drag();
                                        cx.notify();
                                        return false;
                                    }
                                    if drag.target == ScrollbarTarget::SplitDivider
                                        && this.view_mode != ViewMode::Split
                                    {
                                        this.clear_scrollbar_drag();
                                        cx.notify();
                                        return false;
                                    }
                                    let mx = ev.position.x.as_f32();
                                    let my = ev.position.y.as_f32();
                                    let moved = (mx - drag.last_x).abs() + (my - drag.last_y).abs();

                                    if ev.dragging() {
                                        drag.last_x = mx;
                                        drag.last_y = my;
                                        match drag.target {
                                            ScrollbarTarget::Canvas => {
                                                let (canvas_top, track_h) =
                                                    this.canvas_viewport_metrics(window);
                                                let (_, thumb_h, scrollable) =
                                                    this.scrollbar_thumb_metrics(track_h);
                                                if scrollable {
                                                    let grab = drag.grab_ratio * thumb_h;
                                                    let local_y = my - canvas_top;
                                                    let rail_h = (track_h - 8.0).max(28.0);
                                                    let travel = (rail_h - thumb_h).max(1.0);
                                                    let ratio = (local_y - 4.0 - grab) / travel;
                                                    this.scroll_canvas_to_ratio(ratio);
                                                }
                                            }
                                            ScrollbarTarget::Sidebar => {
                                                let (sb_top, track_h) =
                                                    this.sidebar_viewport_metrics(window);
                                                let (_, thumb_h, scrollable) =
                                                    this.sidebar_scrollbar_thumb_metrics(track_h);
                                                if scrollable {
                                                    let grab = drag.grab_ratio * thumb_h;
                                                    let local_y = my - sb_top;
                                                    let rail_h = (track_h - 8.0).max(24.0);
                                                    let travel = (rail_h - thumb_h).max(1.0);
                                                    let ratio = (local_y - 4.0 - grab) / travel;
                                                    this.scroll_sidebar_to_ratio(ratio);
                                                }
                                            }
                                            ScrollbarTarget::SplitDivider => {
                                                let (backdrop_left, _, _, _, avail) =
                                                    this.split_pane_metrics(window);
                                                let desired_left = mx - backdrop_left - 14.0 - 6.0;
                                                this.split_ratio =
                                                    (desired_left / avail.max(1.0)).clamp(0.22, 0.78);
                                            }
                                        }
                                        this.scrollbar_drag = Some(drag);
                                        this.request_coalesced_drag_notify(cx);
                                        return true;
                                    }

                                    if moved >= 10.0 && ev.pressed_button.is_none() {
                                        this.clear_scrollbar_drag();
                                        cx.notify();
                                    }
                                    return false;
                                }

                                // B) 全模式鼠标划词与跨块拖拽选区
                                let Some(mut sdrag) = this.drag_select else {
                                    this.drag_select_flag.set(false);
                                    return false;
                                };
                                let mx = ev.position.x.as_f32();
                                let my = ev.position.y.as_f32();
                                let moved_since_last =
                                    (mx - sdrag.last_x).abs() + (my - sdrag.last_y).abs();

                                if !ev.dragging() {
                                    if moved_since_last >= 10.0 && ev.pressed_button.is_none() {
                                        this.clear_drag_select();
                                        cx.notify();
                                    }
                                    return false;
                                }

                                sdrag.last_x = mx;
                                sdrag.last_y = my;

                                // 纯源码模式下，只要鼠标还停在起始激活块内部，就不打断 Textarea 原生单块划词；
                                // 一旦越出该块纵坐标或进入其它块，立刻升级为全画布跨块选区。
                                if sdrag.deferred_source_multi && !sdrag.promoted {
                                    let anchor_box = this
                                        .visible_row_bounds
                                        .borrow()
                                        .iter()
                                        .copied()
                                        .find(|b| b.source_pane && b.ix == sdrag.anchor.block_ix);
                                    let crossed = if let Some(ab) = anchor_box {
                                        my < ab.y - 2.0 || my > ab.y + ab.h + 2.0
                                    } else {
                                        (my - sdrag.start_y).abs() >= 18.0
                                    };
                                    if !crossed {
                                        this.drag_select = Some(sdrag);
                                        return false;
                                    }
                                    sdrag.promoted = true;
                                    sdrag.deferred_source_multi = false;
                                    if this.active_block.is_some() {
                                        this.commit_active_block(Some(window), cx);
                                    }
                                }

                                // 流式视图 / 分栏模式：拖动位移 >= 5px 即刻升级为可见选区（支持单块划词与跨块连选）
                                if !sdrag.promoted {
                                    let dist = ((mx - sdrag.start_x).powi(2)
                                        + (my - sdrag.start_y).powi(2))
                                    .sqrt();
                                    if dist < 5.0 {
                                        this.drag_select = Some(sdrag);
                                        return false;
                                    }
                                    sdrag.promoted = true;
                                    if this.active_block.is_some() {
                                        this.commit_active_block(Some(window), cx);
                                    }
                                    this.focus_handle.focus(window, cx);
                                }

                                // 拖拽靠近画布上下边缘时平滑自动滚动，方便一次拉选跨屏多块内容。
                                let (canvas_top, canvas_h) = this.canvas_viewport_metrics(window);
                                let edge = 36.0f32;
                                if sdrag.last_autoscroll.elapsed() >= Duration::from_millis(24) {
                                    if my < canvas_top + edge {
                                        let step = ((canvas_top + edge - my) * 0.65).clamp(12.0, 48.0);
                                        this.scroll_canvas_by_pixels(step);
                                        sdrag.last_autoscroll = Instant::now();
                                    } else if my > canvas_top + canvas_h - edge {
                                        let step =
                                            ((my - (canvas_top + canvas_h - edge)) * 0.65)
                                                .clamp(12.0, 48.0);
                                        this.scroll_canvas_by_pixels(-step);
                                        sdrag.last_autoscroll = Instant::now();
                                    }
                                }

                                if let Some(focus) =
                                    this.resolve_pointer_to_selection_point(sdrag.source_pane, mx, my)
                                {
                                    this.canvas_selection = Some(CanvasSelection {
                                        anchor: sdrag.anchor,
                                        focus,
                                        source_pane: sdrag.source_pane,
                                    });
                                    this.selected_block = Some(focus.block_ix);
                                }

                                this.drag_select = Some(sdrag);
                                this.request_coalesced_select_notify(cx);
                                true
                            });
                            if should_stop {
                                cx.stop_propagation();
                            }
                        }
                    });

                    window.on_mouse_event({
                        let entity = entity_up.clone();
                        let dragging_flag = flag_up.clone();
                        let select_flag = sel_up.clone();
                        move |ev: &MouseUpEvent, phase, window, cx| {
                            if !phase.capture()
                                || ev.button != MouseButton::Left
                                || (!dragging_flag.get() && !select_flag.get())
                            {
                                return;
                            }
                            let should_stop = entity.update(cx, |this, cx| {
                                if let Some(drag) = this.scrollbar_drag {
                                    this.clear_scrollbar_drag();
                                    match drag.target {
                                        ScrollbarTarget::Canvas => {
                                            let (canvas_top, track_h) =
                                                this.canvas_viewport_metrics(window);
                                            let (_, thumb_h, scrollable) =
                                                this.scrollbar_thumb_metrics(track_h);
                                            if scrollable {
                                                let grab = drag.grab_ratio * thumb_h;
                                                let local_y = ev.position.y.as_f32() - canvas_top;
                                                let rail_h = (track_h - 8.0).max(28.0);
                                                let travel = (rail_h - thumb_h).max(1.0);
                                                let ratio = (local_y - 4.0 - grab) / travel;
                                                this.scroll_canvas_to_ratio(ratio);
                                            }
                                        }
                                        ScrollbarTarget::Sidebar => {
                                            let (sb_top, track_h) =
                                                this.sidebar_viewport_metrics(window);
                                            let (_, thumb_h, scrollable) =
                                                this.sidebar_scrollbar_thumb_metrics(track_h);
                                            if scrollable {
                                                let grab = drag.grab_ratio * thumb_h;
                                                let local_y = ev.position.y.as_f32() - sb_top;
                                                let rail_h = (track_h - 8.0).max(24.0);
                                                let travel = (rail_h - thumb_h).max(1.0);
                                                let ratio = (local_y - 4.0 - grab) / travel;
                                                this.scroll_sidebar_to_ratio(ratio);
                                            }
                                        }
                                        ScrollbarTarget::SplitDivider => {
                                            let (backdrop_left, _, _, _, avail) =
                                                this.split_pane_metrics(window);
                                            let desired_left =
                                                ev.position.x.as_f32() - backdrop_left - 14.0 - 6.0;
                                            this.split_ratio =
                                                (desired_left / avail.max(1.0)).clamp(0.22, 0.78);
                                            let (_, left_w, right_w, _, _) =
                                                this.split_pane_metrics(window);
                                            this.last_split_left_w = left_w;
                                            this.last_preview_content_w =
                                                (right_w - 26.0).max(120.0);
                                            this.rebuild_all_heights();
                                        }
                                    }
                                    cx.notify();
                                    return true;
                                }

                                if let Some(sdrag) = this.drag_select {
                                    this.clear_drag_select();
                                    if sdrag.promoted {
                                        let mx = ev.position.x.as_f32();
                                        let my = ev.position.y.as_f32();
                                        if let Some(focus) = this.resolve_pointer_to_selection_point(
                                            sdrag.source_pane,
                                            mx,
                                            my,
                                        ) {
                                            let next_sel = CanvasSelection {
                                                anchor: sdrag.anchor,
                                                focus,
                                                source_pane: sdrag.source_pane,
                                            };
                                            if next_sel.is_empty() {
                                                this.canvas_selection = None;
                                            } else {
                                                this.canvas_selection = Some(next_sel);
                                            }
                                        }
                                        this.suppress_click_activate_until =
                                            Some(Instant::now() + Duration::from_millis(320));
                                        this.focus_handle.focus(window, cx);
                                        cx.notify();
                                        return true;
                                    }
                                }
                                false
                            });
                            if should_stop {
                                cx.stop_propagation();
                            }
                        }
                    });
                },
            ))
    }

    fn canvas_scrollbar(&self, track_h: f32, t: Theme, cx: &mut Context<Self>) -> impl IntoElement {
        let (thumb_top, thumb_h, scrollable) = self.scrollbar_thumb_metrics(track_h);
        let dragging = self.is_canvas_scrollbar_dragging();
        let active = dragging || self.scrollbar_hovered;
        let thumb_w = if active { 10.0 } else { 7.0 };
        let thumb_color = if !scrollable {
            t.border_hairline
        } else if dragging {
            t.accent
        } else if self.scrollbar_hovered {
            t.text_secondary
        } else {
            t.text_muted
        };

        div()
            .id("canvas-scrollbar-rail")
            .w(px(16.0))
            .h_full()
            .flex_shrink_0()
            .bg(rgb(t.bg_frame))
            .flex()
            .flex_row()
            .cursor_pointer()
            .on_hover(cx.listener(|this, hovered: &bool, _window, cx| {
                if this.scrollbar_hovered != *hovered {
                    this.scrollbar_hovered = *hovered;
                    cx.notify();
                }
            }))
            .on_scroll(cx.listener(|this, ev: &ScrollEvent, _window, cx| {
                let delta = ev.delta.pixel_delta(px(24.0));
                this.scroll_canvas_by_pixels(delta.y.as_f32());
                cx.notify();
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, ev: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    this.open_menu = None;
                    let (canvas_top, track_h) = this.canvas_viewport_metrics(window);
                    let (thumb_top, thumb_h, scrollable) = this.scrollbar_thumb_metrics(track_h);
                    if !scrollable {
                        cx.notify();
                        return;
                    }
                    let mx = ev.position.x.as_f32();
                    let my = ev.position.y.as_f32();
                    let local_y = (my - canvas_top).clamp(0.0, track_h);
                    this.scrollbar_drag_gen = this.scrollbar_drag_gen.wrapping_add(1);
                    let generation = this.scrollbar_drag_gen;

                    let grab_ratio = if local_y >= thumb_top && local_y <= thumb_top + thumb_h {
                        ((local_y - thumb_top) / thumb_h.max(1.0)).clamp(0.0, 1.0)
                    } else {
                        let grab = thumb_h * 0.5;
                        let travel = (track_h - 8.0 - thumb_h).max(1.0);
                        let ratio = (local_y - 4.0 - grab) / travel;
                        this.scroll_canvas_to_ratio(ratio);
                        0.5
                    };

                    this.set_scrollbar_drag(ScrollbarDragState {
                        target: ScrollbarTarget::Canvas,
                        grab_ratio,
                        last_x: mx,
                        last_y: my,
                        last_notify: Instant::now(),
                        trailing_scheduled: false,
                        generation,
                    });
                    cx.notify();
                }),
            )
            .child(div().w(px(1.0)).h_full().bg(rgb(t.border_hairline)))
            .child(
                div()
                    .flex_1()
                    .h_full()
                    .relative()
                    .overflow_hidden()
                    .child(
                        div()
                            .absolute()
                            .top(px(thumb_top))
                            .left(px((15.0 - thumb_w) * 0.5))
                            .w(px(thumb_w))
                            .h(px(thumb_h))
                            .rounded(px(5.0))
                            .bg(rgb(thumb_color)),
                    ),
            )
    }

    fn canvas(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme();
        let entity = cx.entity();
        let item_sizes = self.item_sizes.clone();
        let (_, track_h) = self.canvas_viewport_metrics(window);
        let (_, _, _, divider_left, _) = self.split_pane_metrics(window);
        let selection_bar = self.selection_floating_bar(t, cx);

        let mut backdrop = div()
            .id("canvas-backdrop")
            .relative()
            .flex_1()
            .min_w_0()
            .h_full()
            .overflow_hidden()
            .on_scroll(cx.listener(|_this, _ev, _window, cx| {
                // 滚轮滚动时通知视图重绘，保证右侧滚动条滑块 120Hz 实时跟随。
                cx.notify();
            }))
            .on_click(cx.listener(|this, _ev: &ClickEvent, window, cx| {
                if this.should_suppress_click_activate() {
                    return;
                }
                if this.canvas_selection.is_some() {
                    this.clear_canvas_selection();
                    cx.notify();
                    return;
                }
                if this.view_mode == ViewMode::Source {
                    if this.active_block.is_some() {
                        let handle = this.input.read(cx).focus_handle(cx);
                        handle.focus(window, cx);
                    } else if this.doc.block_count() > 0 {
                        let last = this.doc.block_count() - 1;
                        let end = this.doc.edit_text(last).len();
                        this.activate_block_with_cursor(last, Some(end), window, cx);
                    }
                    return;
                }
                // 点击 780px 栏宽之外的画布留白区 -> 立即提交当前激活块。
                if this.active_block.is_some() {
                    this.commit_active_block(Some(window), cx);
                }
            }))
            .child(
                v_virtual_list(
                    entity,
                    "velo-md-blocks",
                    item_sizes,
                    move |this: &mut Self,
                          range: Range<usize>,
                          window: &mut Window,
                          cx: &mut Context<Self>| {
                        let t = this.theme();
                        let scale_factor = window.scale_factor().clamp(1.0, 4.0);
                        this.last_scale_factor = scale_factor;
                        let (_, split_left_w, split_right_w, _, _) = this.split_pane_metrics(window);
                        this.last_split_left_w = split_left_w;
                        let content_w = this.preview_content_width(window);
                        this.last_preview_content_w = content_w;
                        let source_w = this.source_content_width(window);
                        this.last_source_content_w = source_w;
                        this.visible_window.0.store(range.start, Ordering::Relaxed);
                        this.visible_window.1.store(range.end, Ordering::Relaxed);
                        this.visible_row_bounds.borrow_mut().clear();

                        let current_match_block = this.matches.get(this.match_cursor).copied();
                        let view_mode = this.view_mode;
                        let prefetch_after = range.end;
                        let row_bounds_store = this.visible_row_bounds.clone();
                        let live_col_w = content_w + 26.0;
                        let source_col_w = source_w + 24.0;

                        let rows = range
                            .map(|ix| {
                                let active = this.active_block == Some(ix);
                                let row_height = this
                                    .item_sizes
                                    .get(ix)
                                    .map(|s| s.height)
                                    .unwrap_or(px(38.0));
                                let row_h_f32 = row_height.as_f32();

                                match view_mode {
                                    ViewMode::Live => {
                                        let inner: AnyElement = if active {
                                            this.render_active_block(ix, t, cx)
                                        } else {
                                            this.render_preview_block(
                                                ix,
                                                scale_factor,
                                                content_w,
                                                current_match_block,
                                                t,
                                                cx,
                                            )
                                        };
                                        let probe_store = row_bounds_store.clone();
                                        div()
                                            .h(row_height)
                                            .w_full()
                                            .flex()
                                            .justify_center()
                                            .px(px(16.0))
                                            .child(
                                                div()
                                                    .relative()
                                                    .w(px(COLUMN_WIDTH))
                                                    .max_w_full()
                                                    .h_full()
                                                    .child(row_bounds_probe(
                                                        probe_store,
                                                        ix,
                                                        false,
                                                        live_col_w,
                                                        row_h_f32,
                                                    ))
                                                    .child(inner),
                                            )
                                            .into_any_element()
                                    }
                                    ViewMode::Source => {
                                        let inner: AnyElement = if active {
                                            this.render_source_active_block(ix, source_w, t, cx)
                                        } else {
                                            this.render_source_plain_block(
                                                ix,
                                                source_w,
                                                current_match_block,
                                                t,
                                                cx,
                                            )
                                        };
                                        let probe_store = row_bounds_store.clone();
                                        div()
                                            .h(row_height)
                                            .w_full()
                                            .flex()
                                            .justify_center()
                                            .px(px(16.0))
                                            .child(
                                                div()
                                                    .relative()
                                                    .w(px(SOURCE_COLUMN_WIDTH))
                                                    .max_w_full()
                                                    .h_full()
                                                    .child(row_bounds_probe(
                                                        probe_store,
                                                        ix,
                                                        true,
                                                        source_col_w,
                                                        row_h_f32,
                                                    ))
                                                    .child(inner),
                                            )
                                            .into_any_element()
                                    }
                                    ViewMode::Split => {
                                        let left_el: AnyElement = if active {
                                            this.render_active_block(ix, t, cx)
                                        } else {
                                            this.render_source_block(
                                                ix,
                                                current_match_block,
                                                t,
                                                cx,
                                            )
                                        };
                                        let right_el: AnyElement = if active {
                                            let draft = this.input.read(cx).value().to_string();
                                            this.render_live_draft_preview(
                                                ix,
                                                &draft,
                                                scale_factor,
                                                t,
                                                cx,
                                            )
                                        } else {
                                            this.render_preview_block(
                                                ix,
                                                scale_factor,
                                                content_w,
                                                current_match_block,
                                                t,
                                                cx,
                                            )
                                        };
                                        let probe_left = row_bounds_store.clone();
                                        let probe_right = row_bounds_store.clone();
                                        div()
                                            .h(row_height)
                                            .w_full()
                                            .px(px(14.0))
                                            .flex()
                                            .flex_row()
                                            .child(
                                                div()
                                                    .relative()
                                                    .w(px(split_left_w))
                                                    .flex_shrink_0()
                                                    .h_full()
                                                    .overflow_hidden()
                                                    .child(row_bounds_probe(
                                                        probe_left,
                                                        ix,
                                                        true,
                                                        split_left_w,
                                                        row_h_f32,
                                                    ))
                                                    .child(left_el),
                                            )
                                            .child(div().w(px(12.0)).flex_shrink_0().h_full())
                                            .child(
                                                div()
                                                    .relative()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .h_full()
                                                    .overflow_hidden()
                                                    .child(row_bounds_probe(
                                                        probe_right,
                                                        ix,
                                                        false,
                                                        split_right_w,
                                                        row_h_f32,
                                                    ))
                                                    .child(right_el),
                                            )
                                            .into_any_element()
                                    }
                                }
                            })
                            .collect::<Vec<_>>();
                        // 拖拽主画布滚动条或分栏线高速掠过时暂停 Lookahead-3 预加载，松手立即恢复。
                        if !this.is_canvas_scrollbar_dragging() && !this.is_split_divider_dragging()
                        {
                            this.schedule_lookahead_images(prefetch_after, scale_factor, cx);
                        }
                        rows
                    },
                )
                .track_scroll(&self.scroll_handle),
            );

        if self.view_mode == ViewMode::Split {
            backdrop = backdrop.child(self.split_pane_resizer(divider_left, t, cx));
        }
        if let Some(bar) = selection_bar {
            backdrop = backdrop.child(bar);
        }

        div()
            .flex_1()
            .min_w_0()
            .h_full()
            .flex()
            .flex_row()
            .bg(rgb(t.bg_canvas))
            .child(backdrop)
            .child(self.canvas_scrollbar(track_h, t, cx))
    }

    /// 纯源码模式非激活态原样显示块：无边框、无卡片、无 `#序号`、不截断，点击任意字符原地直编且 0px 跳动，
    /// 并支持向下/向上拖出块边界时无缝升级为跨块文本选区。
    fn render_source_plain_block(
        &mut self,
        ix: usize,
        source_w: f32,
        current_match_block: Option<usize>,
        t: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let body = self.doc.edit_text(ix);
        if !self.is_canvas_scrollbar_dragging()
            && self.maybe_sync_source_block_height(ix, &body, source_w)
        {
            cx.notify();
        }
        let (font_px, line_h) = self.source_metrics();
        let trailing_gap = self.source_trailing_gap(ix);
        let is_current_match = current_match_block == Some(ix);
        let is_search_hit = self.search_open && self.match_set.contains(&ix);
        let sel_range = self.block_selection_byte_range(ix, true, &body);

        let bounds_cell: Rc<Cell<Option<Bounds<Pixels>>>> = Rc::new(Cell::new(None));
        let bounds_probe = bounds_cell.clone();
        let bounds_click = bounds_cell.clone();

        let text_el: AnyElement = if let Some(sel) = sel_range {
            let hl = merge_text_selection_highlight(&body, Vec::new(), sel, t);
            StyledText::new(body).with_highlights(hl).into_any_element()
        } else {
            body.into_any_element()
        };

        let mut text_div = div()
            .w_full()
            .min_w_0()
            .text_size(px(font_px))
            .line_height(px(line_h))
            .text_color(rgb(t.text_primary))
            .child(text_el);
        if !self.settings.font_family.trim().is_empty() {
            text_div = text_div.font_family(SharedString::from(
                self.settings.font_family.trim().to_owned(),
            ));
        }

        let mut row = div()
            .id(("src-plain", ix))
            .relative()
            .w_full()
            .h_full()
            .px(px(12.0))
            .pt(px(3.0))
            .pb(px(trailing_gap))
            .cursor_text()
            .overflow_hidden()
            .on_click(cx.listener(|_this, _ev: &ClickEvent, _window, cx| {
                cx.stop_propagation();
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, ev: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    this.open_menu = None;
                    this.vertical_goal_x = None;
                    let mx = ev.position.x.as_f32();
                    let my = ev.position.y.as_f32();
                    let text = this.doc.edit_text(ix);
                    let click_offset = if let Some(b) = bounds_click.get() {
                        let (fp, lh) = this.source_metrics();
                        let sw = this.source_content_width(window);
                        let local_x = (mx - b.origin.x.as_f32() - 12.0).max(0.0);
                        let local_y = (my - b.origin.y.as_f32() - 3.0).max(0.0);
                        let vlines = Self::source_visual_lines(&text, sw, fp);
                        let row_idx = ((local_y / lh.max(1.0)).floor() as usize)
                            .min(vlines.len().saturating_sub(1));
                        Self::byte_offset_at_visual_x(&text, vlines[row_idx].clone(), local_x, fp)
                    } else {
                        text.len()
                    };
                    let pt = CanvasSelectionPoint {
                        block_ix: ix,
                        offset: click_offset,
                    };
                    if ev.modifiers.shift {
                        let anchor = this
                            .canvas_selection
                            .map(|s| s.anchor)
                            .or_else(|| {
                                this.active_block.or(this.selected_block).map(|bix| {
                                    CanvasSelectionPoint {
                                        block_ix: bix,
                                        offset: 0,
                                    }
                                })
                            })
                            .unwrap_or(pt);
                        if this.active_block.is_some() {
                            this.commit_active_block(Some(window), cx);
                        }
                        this.canvas_selection = Some(CanvasSelection {
                            anchor,
                            focus: pt,
                            source_pane: true,
                        });
                        this.selected_block = Some(ix);
                        this.suppress_click_activate_until =
                            Some(Instant::now() + Duration::from_millis(320));
                        this.focus_handle.focus(window, cx);
                        cx.notify();
                        return;
                    }
                    this.clear_canvas_selection();
                    this.activate_block_with_cursor(ix, Some(click_offset), window, cx);
                    this.start_drag_select(pt, true, mx, my, true);
                }),
            )
            .child(
                div()
                    .absolute()
                    .top_0()
                    .left_0()
                    .w(px(0.0))
                    .h(px(0.0))
                    .child(gpui_kit::canvas(
                        |_, _, _| (),
                        move |bounds, (), _, _| {
                            bounds_probe.set(Some(bounds));
                        },
                    )),
            )
            .child(text_div);

        if is_current_match {
            row = row
                .bg(rgb(t.accent_soft_bg))
                .border_l_2()
                .border_color(rgb(t.accent));
        } else if is_search_hit {
            row = row
                .bg(rgb(t.amber_soft_bg))
                .border_l_2()
                .border_color(rgb(t.amber));
        }

        row.into_any_element()
    }

    /// 纯源码模式激活态无框直编区：无弹框、无顶栏、无边框，与原样显示完全同位同高并支持上下左右跨块游走。
    fn render_source_active_block(
        &self,
        ix: usize,
        source_w: f32,
        t: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (font_px, line_h) = self.source_metrics();
        let trailing_gap = self.source_trailing_gap(ix);
        let live_text = self.input.read(cx).value();
        let (editor_h, _) = self.source_editor_and_row_height(ix, live_text.as_ref(), source_w);
        let ta_h = (editor_h - 3.0).max(line_h + 2.0);

        let mut ta = Textarea::new(&self.input)
            .appearance(false)
            .bordered(false)
            .w_full()
            .h(px(ta_h))
            .p_0()
            .text_size(px(font_px))
            .line_height(px(line_h))
            .text_color(rgb(t.text_primary));
        if !self.settings.font_family.trim().is_empty() {
            ta = ta.font_family(SharedString::from(
                self.settings.font_family.trim().to_owned(),
            ));
        }

        div()
            .id(("src-active", ix))
            .w_full()
            .h_full()
            .px(px(12.0))
            .pt(px(3.0))
            .pb(px(trailing_gap))
            .cursor_text()
            .capture_action(cx.listener(|this, _action: &Paste, window, cx| {
                if this.try_intercept_active_paste(window, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _action: &Undo, window, cx| {
                if this.try_intercept_active_undo(window, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _action: &Redo, window, cx| {
                if this.try_intercept_active_redo(window, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, action: &Enter, window, cx| {
                if !action.secondary
                    && !action.shift
                    && this.try_handle_active_enter(window, cx)
                {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _action: &IndentInline, window, cx| {
                if this.try_confirm_fence_popup(window, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _action: &Escape, _window, cx| {
                if this.try_dismiss_fence_popup(cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _action: &MoveUp, window, cx| {
                if this.try_fence_popup_move(-1, cx)
                    || this.try_cross_block_vertical_move(-1, window, cx)
                {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _action: &MoveDown, window, cx| {
                if this.try_fence_popup_move(1, cx)
                    || this.try_cross_block_vertical_move(1, window, cx)
                {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _action: &MoveLeft, window, cx| {
                if this.try_cross_block_horizontal_move(-1, window, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _action: &MoveRight, window, cx| {
                if this.try_cross_block_horizontal_move(1, window, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                let key = ev.keystroke.key.as_str();
                let m = ev.keystroke.modifiers;
                let cmd = m.control || m.platform;
                let is_paste = (cmd && !m.alt && key == "v")
                    || (m.shift && !cmd && !m.alt && key == "insert");
                if is_paste && this.try_intercept_active_paste(window, cx) {
                    cx.stop_propagation();
                    return;
                }
                if cmd && !m.alt {
                    if key == "z" {
                        let handled = if m.shift {
                            this.try_intercept_active_redo(window, cx)
                        } else {
                            this.try_intercept_active_undo(window, cx)
                        };
                        if handled {
                            cx.stop_propagation();
                            return;
                        }
                    } else if key == "y"
                        && !m.shift
                        && this.try_intercept_active_redo(window, cx)
                    {
                        cx.stop_propagation();
                        return;
                    }
                }
                if !cmd && !m.alt && !m.shift {
                    let handled = match key {
                        "up" => {
                            this.try_fence_popup_move(-1, cx)
                                || this.try_cross_block_vertical_move(-1, window, cx)
                        }
                        "down" => {
                            this.try_fence_popup_move(1, cx)
                                || this.try_cross_block_vertical_move(1, window, cx)
                        }
                        "left" => this.try_cross_block_horizontal_move(-1, window, cx),
                        "right" => this.try_cross_block_horizontal_move(1, window, cx),
                        "enter" => this.try_handle_active_enter(window, cx),
                        "tab" => this.try_confirm_fence_popup(window, cx),
                        "escape" => this.try_dismiss_fence_popup(cx),
                        _ => false,
                    };
                    if handled {
                        cx.stop_propagation();
                    }
                }
            }))
            .on_click(cx.listener(|_this, _ev: &ClickEvent, _window, cx| {
                cx.stop_propagation();
            }))
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                let key = ev.keystroke.key.as_str();
                let m = ev.keystroke.modifiers;
                let cmd = m.control || m.platform;
                if key == "enter" && cmd {
                    cx.stop_propagation();
                    let anchor = this.active_block.or(this.selected_block);
                    if m.shift {
                        this.insert_and_edit_before(anchor, window, cx);
                    } else {
                        this.insert_and_edit_after(anchor, window, cx);
                    }
                }
            }))
            .child(ta)
            .into_any_element()
    }

    /// 渲染纯源码块卡片（供「分栏对照模式」左侧窗格使用，支持拖拽划词与跨块连选）。
    fn render_source_block(
        &self,
        ix: usize,
        current_match_block: Option<usize>,
        t: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let is_current_match = current_match_block == Some(ix);
        let is_search_hit = self.search_open && self.match_set.contains(&ix);
        let is_selected = self.selected_block == Some(ix);
        let is_in_sel = self.is_block_in_canvas_selection(ix, true);
        let is_hard = self.doc.hard_splits.get(ix).copied().unwrap_or(false);

        let border_color = if is_current_match || is_in_sel {
            t.accent
        } else if is_search_hit {
            t.amber
        } else if is_selected {
            t.border_subtle
        } else {
            t.border_hairline
        };

        let raw = if is_hard {
            truncate(&self.doc.row_text(ix), 240)
        } else {
            let body = self.doc.edit_text(ix);
            if body.trim().is_empty() {
                "（空白段落 — 点击编辑源码）".to_owned()
            } else {
                truncate(&body, 4096)
            }
        };
        let raw_el: AnyElement = if let Some(sel) = self.block_selection_byte_range(ix, true, &raw) {
            let hl = merge_text_selection_highlight(&raw, Vec::new(), sel, t);
            StyledText::new(raw).with_highlights(hl).into_any_element()
        } else {
            raw.into_any_element()
        };

        div()
            .id(("src-row", ix))
            .w_full()
            .h_full()
            .py(px(3.0))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, ev: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    this.open_menu = None;
                    let mx = ev.position.x.as_f32();
                    let my = ev.position.y.as_f32();
                    let hit = this
                        .visible_row_bounds
                        .borrow()
                        .iter()
                        .copied()
                        .find(|b| b.source_pane && b.ix == ix);
                    let off = if let Some(b) = hit {
                        this.map_pointer_to_block_offset(ix, true, mx, my, b.x, b.y, b.w, b.h)
                    } else {
                        0
                    };
                    let pt = CanvasSelectionPoint {
                        block_ix: ix,
                        offset: off,
                    };
                    if ev.modifiers.shift {
                        let anchor = this
                            .canvas_selection
                            .map(|s| s.anchor)
                            .or_else(|| {
                                this.selected_block.map(|bix| CanvasSelectionPoint {
                                    block_ix: bix,
                                    offset: 0,
                                })
                            })
                            .unwrap_or(pt);
                        if this.active_block.is_some() {
                            this.commit_active_block(Some(window), cx);
                        }
                        this.canvas_selection = Some(CanvasSelection {
                            anchor,
                            focus: pt,
                            source_pane: true,
                        });
                        this.selected_block = Some(ix);
                        this.suppress_click_activate_until =
                            Some(Instant::now() + Duration::from_millis(320));
                        this.focus_handle.focus(window, cx);
                        cx.notify();
                        return;
                    }
                    if this.canvas_selection.is_some() {
                        this.canvas_selection = None;
                        cx.notify();
                    }
                    this.start_drag_select(pt, true, mx, my, false);
                }),
            )
            .on_click(cx.listener(move |this, _ev: &ClickEvent, window, cx| {
                cx.stop_propagation();
                if this.should_suppress_click_activate() {
                    return;
                }
                this.clear_canvas_selection();
                this.activate_block(ix, window, cx);
            }))
            .child(
                div()
                    .w_full()
                    .h_full()
                    .px(px(10.0))
                    .py(px(7.0))
                    .rounded(px(7.0))
                    .border_1()
                    .border_color(rgb(border_color))
                    .bg(rgb(t.bg_code_card))
                    .hover(move |s| s.bg(rgb(t.bg_hover)))
                    .cursor_text()
                    .overflow_hidden()
                    .flex()
                    .flex_row()
                    .items_start()
                    .gap(px(10.0))
                    .child(
                        div()
                            .w(px(36.0))
                            .text_size(px(10.0))
                            .text_color(rgb(t.text_muted))
                            .child(format!("#{}", ix + 1)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(12.5))
                            .line_height(px(19.0))
                            .text_color(rgb(if is_hard {
                                t.amber
                            } else {
                                t.text_primary
                            }))
                            .child(raw_el),
                    ),
            )
            .into_any_element()
    }

    /// 分栏对照模式右侧实时草稿渲染：左栏键入时同步渲染富文本与 Typst 公式。
    fn render_live_draft_preview(
        &mut self,
        ix: usize,
        draft: &str,
        scale_factor: f32,
        t: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let tm = self.settings.typography_metrics();
        let node_gap = tm.paragraph_gap.clamp(2.0, 32.0);
        let block = markdown::parse_rich_block(draft);
        self.current_preview_sel = None;
        self.preview_text_cursor = 0;
        let mut container = div()
            .w_full()
            .h_full()
            .px(px(12.0))
            .py(px(8.0))
            .rounded(px(8.0))
            .border_1()
            .border_color(rgb(t.accent_soft_bg))
            .bg(rgb(t.bg_elevated))
            .flex()
            .flex_col()
            .gap(px(node_gap))
            .overflow_hidden();
        if !self.settings.font_family.trim().is_empty() {
            container = container.font_family(SharedString::from(
                self.settings.font_family.trim().to_owned(),
            ));
        }

        if block.nodes.is_empty() {
            return container
                .child(
                    div()
                        .text_size(px(12.5))
                        .italic()
                        .text_color(rgb(t.text_muted))
                        .child("实时预览区（在左侧输入 Markdown 或 $LaTeX$ 公式…）"),
                )
                .into_any_element();
        }

        let is_single_math = block.nodes.len() == 1
            && matches!(block.nodes.first(), Some(RichNode::DisplayMath { .. }));
        for (node_idx, node) in block.nodes.iter().enumerate() {
            let el = self.render_rich_node(
                ix,
                node_idx,
                node,
                scale_factor,
                is_single_math,
                t,
                cx,
            );
            container = container.child(el);
        }
        container.into_any_element()
    }

    /// 渲染激活态源码编辑卡片：四角分区布局（左上：上方插块/删除/完成；右上：格式与大小信息；左下：下方插块）。
    fn render_active_block(
        &self,
        ix: usize,
        t: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let live_val = self.input.read(cx).value();
        let live_str = live_val.as_ref();
        let live_bytes = live_str.len();
        let live_chars = live_str.chars().count();
        let live_lines = live_str.split('\n').count().max(1);
        let format_label = detect_block_format_label(live_str);

        let base_h = self.base_heights.get(ix).copied().unwrap_or(172.0);
        let disp_h = self.display_height_for(ix, base_h);
        let cur_item_h = self
            .item_sizes
            .get(ix)
            .map(|s| s.height.as_f32())
            .unwrap_or(0.0);
        let computed_h = ((live_lines as f32) * 21.0 + 124.0)
            .clamp(172.0, 650.0)
            .max(disp_h.min(650.0))
            .max(cur_item_h);
        let textarea_h = (computed_h - 94.0).max(76.0);

        div()
            .id(("active-card", ix))
            .w_full()
            .h_full()
            .py(px(4.0))
            .capture_action(cx.listener(|this, _action: &Paste, window, cx| {
                if this.try_intercept_active_paste(window, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _action: &Undo, window, cx| {
                if this.try_intercept_active_undo(window, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _action: &Redo, window, cx| {
                if this.try_intercept_active_redo(window, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, action: &Enter, window, cx| {
                if !action.secondary
                    && !action.shift
                    && this.try_handle_active_enter(window, cx)
                {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _action: &IndentInline, window, cx| {
                if this.try_confirm_fence_popup(window, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _action: &Escape, _window, cx| {
                if this.try_dismiss_fence_popup(cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _action: &MoveUp, window, cx| {
                if this.try_fence_popup_move(-1, cx)
                    || this.try_cross_block_vertical_move(-1, window, cx)
                {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _action: &MoveDown, window, cx| {
                if this.try_fence_popup_move(1, cx)
                    || this.try_cross_block_vertical_move(1, window, cx)
                {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _action: &MoveLeft, window, cx| {
                if this.try_cross_block_horizontal_move(-1, window, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _action: &MoveRight, window, cx| {
                if this.try_cross_block_horizontal_move(1, window, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                let key = ev.keystroke.key.as_str();
                let m = ev.keystroke.modifiers;
                let cmd = m.control || m.platform;
                let is_paste = (cmd && !m.alt && key == "v")
                    || (m.shift && !cmd && !m.alt && key == "insert");
                if is_paste && this.try_intercept_active_paste(window, cx) {
                    cx.stop_propagation();
                    return;
                }
                if cmd && !m.alt {
                    if key == "z" {
                        let handled = if m.shift {
                            this.try_intercept_active_redo(window, cx)
                        } else {
                            this.try_intercept_active_undo(window, cx)
                        };
                        if handled {
                            cx.stop_propagation();
                            return;
                        }
                    } else if key == "y"
                        && !m.shift
                        && this.try_intercept_active_redo(window, cx)
                    {
                        cx.stop_propagation();
                        return;
                    }
                }
                if !cmd && !m.alt && !m.shift {
                    let handled = match key {
                        "up" => {
                            this.try_fence_popup_move(-1, cx)
                                || this.try_cross_block_vertical_move(-1, window, cx)
                        }
                        "down" => {
                            this.try_fence_popup_move(1, cx)
                                || this.try_cross_block_vertical_move(1, window, cx)
                        }
                        "left" => this.try_cross_block_horizontal_move(-1, window, cx),
                        "right" => this.try_cross_block_horizontal_move(1, window, cx),
                        "enter" => this.try_handle_active_enter(window, cx),
                        "tab" => this.try_confirm_fence_popup(window, cx),
                        "escape" => this.try_dismiss_fence_popup(cx),
                        _ => false,
                    };
                    if handled {
                        cx.stop_propagation();
                    }
                }
            }))
            .on_click(cx.listener(|_this, _ev: &ClickEvent, _window, cx| {
                // 编辑态单击/双击留给内部 Textarea 原生选中词/行，绝不抢占放大公式灯箱。
                cx.stop_propagation();
            }))
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                let key = ev.keystroke.key.as_str();
                let m = ev.keystroke.modifiers;
                let cmd = m.control || m.platform;
                if key == "escape" {
                    cx.stop_propagation();
                    if this.try_dismiss_fence_popup(cx)
                        || this
                            .last_key_intercept_at
                            .is_some_and(|t| t.elapsed() < Duration::from_millis(16))
                    {
                        return;
                    }
                    this.commit_active_block(Some(window), cx);
                } else if key == "enter" && cmd {
                    cx.stop_propagation();
                    let anchor = this.active_block.or(this.selected_block);
                    if m.shift {
                        this.insert_and_edit_before(anchor, window, cx);
                    } else {
                        this.insert_and_edit_after(anchor, window, cx);
                    }
                }
            }))
            .child(
                div()
                    .w_full()
                    .h_full()
                    .flex()
                    .flex_row()
                    .gap(px(10.0))
                    .p(px(10.0))
                    .rounded(px(9.0))
                    .border_1()
                    .border_color(rgb(t.accent))
                    .bg(rgb(t.bg_active_block))
                    .child(
                        div()
                            .w(px(3.0))
                            .h_full()
                            .rounded(px(2.0))
                            .bg(rgb(t.accent_bar)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(6.0))
                            // 卡片顶栏：左上角（+ 上方插块 / 删除 / 完成）+ 右上角（格式信息 + 区块大小信息）
                            .child(
                                div()
                                    .w_full()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(8.0))
                                    // 左上角：操作按钮组
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(6.0))
                                            .flex_shrink_0()
                                            .child(
                                                div()
                                                    .id(("active-insert-above", ix))
                                                    .px(px(7.0))
                                                    .py(px(2.0))
                                                    .rounded(px(4.0))
                                                    .bg(rgb(t.bg_elevated))
                                                    .border_1()
                                                    .border_color(rgb(t.border_hairline))
                                                    .text_size(px(10.0))
                                                    .text_color(rgb(t.text_secondary))
                                                    .cursor_pointer()
                                                    .hover(move |s| s.bg(rgb(t.bg_hover)))
                                                    .on_mouse_down(
                                                        MouseButton::Left,
                                                        cx.listener(
                                                            |_this, _ev: &MouseDownEvent, _window, cx| {
                                                                cx.stop_propagation();
                                                            },
                                                        ),
                                                    )
                                                    .on_click(cx.listener(
                                                        move |this, _ev: &ClickEvent, window, cx| {
                                                            cx.stop_propagation();
                                                            this.insert_and_edit_before(
                                                                Some(ix),
                                                                window,
                                                                cx,
                                                            );
                                                        },
                                                    ))
                                                    .child("+ 上方插块"),
                                            )
                                            .child(
                                                div()
                                                    .id(("active-delete", ix))
                                                    .px(px(7.0))
                                                    .py(px(2.0))
                                                    .rounded(px(4.0))
                                                    .bg(rgb(t.danger_bg))
                                                    .text_size(px(10.0))
                                                    .text_color(rgb(t.danger))
                                                    .cursor_pointer()
                                                    .on_mouse_down(
                                                        MouseButton::Left,
                                                        cx.listener(
                                                            |_this, _ev: &MouseDownEvent, _window, cx| {
                                                                cx.stop_propagation();
                                                            },
                                                        ),
                                                    )
                                                    .on_click(cx.listener(
                                                        |this, _ev: &ClickEvent, window, cx| {
                                                            cx.stop_propagation();
                                                            this.delete_active_block(window, cx);
                                                        },
                                                    ))
                                                    .child("删除"),
                                            )
                                            .child(
                                                div()
                                                    .id(("active-done", ix))
                                                    .px(px(8.0))
                                                    .py(px(2.0))
                                                    .rounded(px(4.0))
                                                    .bg(rgb(t.accent_soft_bg))
                                                    .text_size(px(10.0))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(rgb(t.accent_bar))
                                                    .cursor_pointer()
                                                    .on_mouse_down(
                                                        MouseButton::Left,
                                                        cx.listener(
                                                            |_this, _ev: &MouseDownEvent, _window, cx| {
                                                                cx.stop_propagation();
                                                            },
                                                        ),
                                                    )
                                                    .on_click(cx.listener(
                                                        |this, _ev: &ClickEvent, window, cx| {
                                                            cx.stop_propagation();
                                                            this.commit_active_block(
                                                                Some(window),
                                                                cx,
                                                            );
                                                        },
                                                    ))
                                                    .child("完成 (Esc)"),
                                            ),
                                    )
                                    // 右上角：实时格式标签 + 区块大小信息
                                    .child(
                                        div()
                                            .min_w_0()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(6.0))
                                            .overflow_hidden()
                                            .child(
                                                div()
                                                    .px(px(6.0))
                                                    .py(px(1.5))
                                                    .rounded(px(4.0))
                                                    .bg(rgb(t.accent))
                                                    .text_size(px(9.5))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(rgb(0xFFFF_FFFF))
                                                    .flex_shrink_0()
                                                    .child(format_label),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(10.0))
                                                    .text_color(rgb(t.text_muted))
                                                    .whitespace_nowrap()
                                                    .child(format!(
                                                        "#{} · {} · {} 字 · {} 行",
                                                        format_commas(ix + 1),
                                                        format_compact_bytes(live_bytes),
                                                        format_commas(live_chars),
                                                        live_lines
                                                    )),
                                            ),
                                    ),
                            )
                            // 原生多行输入区（承接 Windows/macOS IME 与原生双击划词）
                            .child(Textarea::new(&self.input).h(px(textarea_h)))
                            // 卡片底栏：左下角（+ 下方插块）+ 右下角轻提示
                            .child(
                                div()
                                    .w_full()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(8.0))
                                    .child(
                                        div()
                                            .id(("active-insert-below", ix))
                                            .px(px(7.0))
                                            .py(px(2.0))
                                            .rounded(px(4.0))
                                            .bg(rgb(t.bg_elevated))
                                            .border_1()
                                            .border_color(rgb(t.border_hairline))
                                            .text_size(px(10.0))
                                            .text_color(rgb(t.text_secondary))
                                            .cursor_pointer()
                                            .hover(move |s| s.bg(rgb(t.bg_hover)))
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(
                                                    |_this, _ev: &MouseDownEvent, _window, cx| {
                                                        cx.stop_propagation();
                                                    },
                                                ),
                                            )
                                            .on_click(cx.listener(
                                                move |this, _ev: &ClickEvent, window, cx| {
                                                    cx.stop_propagation();
                                                    this.insert_and_edit_after(
                                                        Some(ix),
                                                        window,
                                                        cx,
                                                    );
                                                },
                                            ))
                                            .child("+ 下方插块"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(9.5))
                                            .text_color(rgb(t.text_muted))
                                            .whitespace_nowrap()
                                            .child("Ctrl+Shift+Enter 上插 · Ctrl+Enter 下插"),
                                    ),
                            ),
                    ),
            )
            .into_any_element()
    }

    /// 渲染预览态富文本块：走视口 AST 缓存，零 Input 开销，支持流式鼠标拖拽单块划词与跨块连选。
    fn render_preview_block(
        &mut self,
        ix: usize,
        scale_factor: f32,
        content_w: f32,
        current_match_block: Option<usize>,
        t: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let is_code_chunk = self.doc.code_chunks.get(ix).copied().unwrap_or(false);
        let is_hard_split = self.doc.hard_splits.get(ix).copied().unwrap_or(false)
            && !is_code_chunk
            && markdown::is_unbroken_hard_chunk(self.doc.block_text(ix).as_bytes());
        let is_current_match = current_match_block == Some(ix);
        let is_search_hit = self.search_open && self.match_set.contains(&ix);
        let is_selected = self.selected_block == Some(ix);
        let is_in_sel = self.is_block_in_canvas_selection(ix, false);

        let border_color = if is_current_match {
            t.accent
        } else if is_in_sel {
            t.accent_bar
        } else if is_search_hit {
            t.amber
        } else if is_selected {
            t.border_subtle
        } else {
            t.bg_canvas
        };

        let tm = self.settings.typography_metrics();
        let pad_v = (tm.paragraph_gap * 0.5 + 3.0).clamp(2.0, 20.0);
        let node_gap = tm.paragraph_gap.clamp(2.0, 32.0);
        let mut container = div()
            .id(("row", ix))
            .w_full()
            .h_full()
            .px(px(12.0))
            .py(px(pad_v))
            .flex()
            .flex_col()
            .gap(px(node_gap))
            .overflow_hidden()
            .rounded(px(8.0))
            .border_1()
            .border_color(rgb(border_color))
            .hover(move |s| s.bg(rgb(t.bg_hover)))
            .cursor_text()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, ev: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    this.open_menu = None;
                    let mx = ev.position.x.as_f32();
                    let my = ev.position.y.as_f32();
                    let hit = this
                        .visible_row_bounds
                        .borrow()
                        .iter()
                        .copied()
                        .find(|b| !b.source_pane && b.ix == ix);
                    let off = if let Some(b) = hit {
                        this.map_pointer_to_block_offset(ix, false, mx, my, b.x, b.y, b.w, b.h)
                    } else {
                        0
                    };
                    let pt = CanvasSelectionPoint {
                        block_ix: ix,
                        offset: off,
                    };
                    if ev.modifiers.shift {
                        let anchor = this
                            .canvas_selection
                            .map(|s| s.anchor)
                            .or_else(|| {
                                this.selected_block.map(|bix| CanvasSelectionPoint {
                                    block_ix: bix,
                                    offset: 0,
                                })
                            })
                            .unwrap_or(pt);
                        if this.active_block.is_some() {
                            this.commit_active_block(Some(window), cx);
                        }
                        this.canvas_selection = Some(CanvasSelection {
                            anchor,
                            focus: pt,
                            source_pane: false,
                        });
                        this.selected_block = Some(ix);
                        this.suppress_click_activate_until =
                            Some(Instant::now() + Duration::from_millis(320));
                        this.focus_handle.focus(window, cx);
                        cx.notify();
                        return;
                    }
                    if this.canvas_selection.is_some() {
                        this.canvas_selection = None;
                        cx.notify();
                    }
                    this.start_drag_select(pt, false, mx, my, false);
                }),
            )
            .on_click(cx.listener(move |this, _ev: &ClickEvent, window, cx| {
                cx.stop_propagation();
                if this.should_suppress_click_activate() {
                    return;
                }
                this.clear_canvas_selection();
                this.activate_block(ix, window, cx);
            }));
        if !self.settings.font_family.trim().is_empty() {
            container = container.font_family(SharedString::from(
                self.settings.font_family.trim().to_owned(),
            ));
        }

        // 4096B 硬截断分块专属防崩卡片（对齐 ui-reference.html）
        if is_hard_split {
            let snippet = truncate(&self.doc.row_text(ix), 190);
            let byte_len = self.doc.blocks.get(ix).map(|b| b.len()).unwrap_or(0);
            let snippet_el: AnyElement =
                if let Some(sel) = self.block_selection_byte_range(ix, false, &snippet) {
                    let hl = merge_text_selection_highlight(&snippet, Vec::new(), sel, t);
                    StyledText::new(snippet)
                        .with_highlights(hl)
                        .into_any_element()
                } else {
                    snippet.into_any_element()
                };
            return container
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(pill_badge(
                            "⚡ HARD CHUNK CAP (4,096B UTF-8 BOUNDARY SPLIT)",
                            t.amber,
                            t.amber_soft_bg,
                        ))
                        .child(
                            div()
                                .text_size(px(10.0))
                                .text_color(rgb(t.text_muted))
                                .child(format!("#{} · {} B · 点击展开源码", format_commas(ix), byte_len)),
                        ),
                )
                .child(
                    div()
                        .w_full()
                        .p(px(8.0))
                        .rounded(px(6.0))
                        .bg(rgb(t.bg_code_card))
                        .border_1()
                        .border_color(rgb(t.border_hairline))
                        .text_size(px(11.5))
                        .line_height(px(17.5))
                        .text_color(rgb(t.text_secondary))
                        .child(snippet_el),
                )
                .into_any_element();
        }

        let block = self.rich_block_for(ix);
        if block.nodes.is_empty() {
            return container
                .child(
                    div()
                        .text_size(px(13.0))
                        .italic()
                        .text_color(rgb(t.text_muted))
                        .child("空白段落 — 点击输入 Markdown 正文、代码块或 $LaTeX$ 公式…"),
                )
                .into_any_element();
        }

        if !self.is_canvas_scrollbar_dragging()
            && !self.is_split_divider_dragging()
            && self.maybe_sync_rich_block_height(ix, &block, content_w)
        {
            cx.notify();
        }

        let is_single_math =
            block.nodes.len() == 1 && matches!(block.nodes.first(), Some(RichNode::DisplayMath { .. }));

        self.current_preview_sel = if is_in_sel {
            let plain = collect_rich_block_plain_text(&block);
            self.block_selection_byte_range(ix, false, &plain)
        } else {
            None
        };
        self.preview_text_cursor = 0;

        for (node_idx, node) in block.nodes.iter().enumerate() {
            if node_idx > 0 {
                self.preview_text_cursor += 1;
            }
            let el = self.render_rich_node(
                ix,
                node_idx,
                node,
                scale_factor,
                is_single_math,
                t,
                cx,
            );
            container = container.child(el);
        }

        self.current_preview_sel = None;
        self.preview_text_cursor = 0;

        container.into_any_element()
    }

    fn render_rich_node(
        &mut self,
        ix: usize,
        node_idx: usize,
        node: &RichNode,
        scale_factor: f32,
        is_single_math: bool,
        t: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let tm = self.settings.typography_metrics();
        let body_weight = gpui_font_weight(tm.font_weight);
        match node {
            RichNode::Heading { level, content } => {
                let (size, line_h) = tm.heading_metrics(*level);
                let color = match *level {
                    1..=4 => t.text_primary,
                    5 => t.text_secondary,
                    _ => t.text_muted,
                };
                let mut h = div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(px(5.0))
                    .child(self.render_inline_items(
                        ix,
                        node_idx,
                        content,
                        size,
                        line_h,
                        FontWeight::BOLD,
                        color,
                        scale_factor,
                        t,
                        cx,
                    ));
                if *level <= 2 {
                    h = h.child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)));
                }
                h.into_any_element()
            }
            RichNode::Paragraph { content } => self
                .render_inline_items(
                    ix,
                    node_idx,
                    content,
                    tm.body_size(),
                    tm.body_line_h(),
                    body_weight,
                    t.text_primary,
                    scale_factor,
                    t,
                    cx,
                )
                .into_any_element(),
            RichNode::Quote { lines } => {
                let (q_size, q_lh) = tm.quote_metrics();
                let mut body = div().flex_1().min_w_0().flex().flex_col().gap(px(4.0));
                for (li, line) in lines.iter().enumerate() {
                    if li > 0 {
                        self.preview_text_cursor += 1;
                    }
                    body = body.child(self.render_inline_items(
                        ix,
                        (node_idx << 4) ^ li,
                        line,
                        q_size,
                        q_lh,
                        body_weight,
                        t.text_secondary,
                        scale_factor,
                        t,
                        cx,
                    ));
                }
                div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .gap(px(10.0))
                    .px(px(10.0))
                    .py(px(8.0))
                    .rounded(px(6.0))
                    .bg(rgb(t.bg_quote))
                    .child(
                        div()
                            .w(px(3.0))
                            .rounded(px(2.0))
                            .bg(rgb(t.accent_bar)),
                    )
                    .child(body)
                    .into_any_element()
            }
            RichNode::List { items } => {
                let (list_sz, list_lh) = tm.list_metrics();
                let mut col = div().w_full().flex().flex_col().gap(px(5.0));
                for (li, item) in items.iter().enumerate() {
                    if li > 0 {
                        self.preview_text_cursor += 1;
                    }
                    let indent = f32::from(item.depth) * 18.0;
                    let marker_el: AnyElement = match item.marker {
                        ListMarker::Bullet(depth) => div()
                            .w(px(16.0))
                            .pt(px(1.0))
                            .text_size(px((list_sz - 1.0).max(11.0)))
                            .text_color(rgb(t.accent_bar))
                            .child(if depth == 0 { "•" } else { "◦" })
                            .into_any_element(),
                        ListMarker::Ordered(n) => div()
                            .min_w(px(20.0))
                            .pt(px(1.0))
                            .text_size(px((list_sz - 1.5).max(11.0)))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(t.text_muted))
                            .child(format!("{n}."))
                            .into_any_element(),
                        ListMarker::Task { checked, ordinal } => {
                            let uid = (ix << 8) ^ ordinal;
                            div()
                                .id(("task-chk", uid))
                                .w(px(20.0))
                                .h(px(20.0))
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded(px(4.0))
                                .text_size(px(list_sz))
                                .text_color(rgb(if checked { t.emerald } else { t.text_muted }))
                                .cursor_pointer()
                                .hover(move |s| s.bg(rgb(t.bg_elevated)))
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|_this, _ev: &MouseDownEvent, _window, cx| {
                                        cx.stop_propagation();
                                    }),
                                )
                                .on_click(cx.listener(move |this, _ev: &ClickEvent, _window, cx| {
                                    cx.stop_propagation();
                                    this.toggle_task(ix, ordinal, cx);
                                }))
                                .child(if checked { "☑" } else { "☐" })
                                .into_any_element()
                        }
                    };

                    let item_color = match item.marker {
                        ListMarker::Task { checked: true, .. } => t.text_muted,
                        _ => t.text_primary,
                    };
                    let content_el = self.render_inline_items(
                        ix,
                        (node_idx << 6) ^ li,
                        &item.content,
                        list_sz,
                        list_lh,
                        body_weight,
                        item_color,
                        scale_factor,
                        t,
                        cx,
                    );
                    col = col.child(
                        div()
                            .w_full()
                            .pl(px(indent))
                            .flex()
                            .flex_row()
                            .items_start()
                            .gap(px(6.0))
                            .child(div().flex_shrink_0().child(marker_el))
                            .child(div().flex_1().min_w_0().child(content_el)),
                    );
                }
                col.into_any_element()
            }
            RichNode::CodeBlock { lang, code } => {
                let display_lang = syntax::language_display_name(lang);
                let lang_accent = syntax::language_accent_color(lang, self.dark);
                let line_count = code.lines().count().max(1);
                let is_copied = self
                    .copied_code_block
                    .is_some_and(|(b, at)| b == ix && at.elapsed() < Duration::from_secs(2));
                let copy_payload = code.clone();
                let copy_uid = (ix << 4) ^ node_idx;

                let seg_start = self.preview_text_cursor;
                let seg_end = seg_start + code.len();
                self.preview_text_cursor = seg_end;
                let syntax_hl = syntax::highlight_code(lang, code, self.dark);
                let final_hl = if let Some(ref sel) = self.current_preview_sel {
                    let ov_s = sel.start.max(seg_start);
                    let ov_e = sel.end.min(seg_end);
                    if ov_s < ov_e {
                        let local = (ov_s - seg_start)..(ov_e - seg_start);
                        merge_text_selection_highlight(code, syntax_hl, local, t)
                    } else {
                        syntax_hl
                    }
                } else {
                    syntax_hl
                };
                let code_el: AnyElement = if final_hl.is_empty() {
                    code.clone().into_any_element()
                } else {
                    StyledText::new(code.clone())
                        .with_highlights(final_hl)
                        .into_any_element()
                };

                div()
                    .w_full()
                    .rounded(px(8.0))
                    .border_1()
                    .border_color(rgb(t.border_hairline))
                    .bg(rgb(t.bg_code_card))
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .h(px(28.0))
                            .px(px(10.0))
                            .bg(rgb(t.bg_code_header))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(7.0))
                                    .child(
                                        div()
                                            .w(px(7.0))
                                            .h(px(7.0))
                                            .rounded(px(4.0))
                                            .bg(rgb(lang_accent)),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(10.5))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(lang_accent))
                                            .child(display_lang),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(10.0))
                                            .text_color(rgb(t.text_muted))
                                            .child(format!("{line_count} 行")),
                                    ),
                            )
                            .child(
                                div()
                                    .id(("copy-code", copy_uid))
                                    .h(px(20.0))
                                    .px(px(8.0))
                                    .flex()
                                    .items_center()
                                    .rounded(px(4.0))
                                    .bg(rgb(if is_copied {
                                        t.emerald_soft_bg
                                    } else {
                                        t.bg_elevated
                                    }))
                                    .text_size(px(10.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(if is_copied {
                                        t.emerald
                                    } else {
                                        t.text_secondary
                                    }))
                                    .cursor_pointer()
                                    .hover(move |s| s.bg(rgb(t.bg_hover)))
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|_this, _ev: &MouseDownEvent, _window, cx| {
                                            cx.stop_propagation();
                                        }),
                                    )
                                    .on_click(cx.listener(
                                        move |this, _ev: &ClickEvent, _window, cx| {
                                            cx.stop_propagation();
                                            cx.write_to_clipboard(ClipboardItem::new_string(
                                                copy_payload.clone(),
                                            ));
                                            this.copied_code_block = Some((ix, Instant::now()));
                                            this.show_toast("✓ 已复制代码块到剪贴板", false);
                                            cx.notify();
                                        },
                                    ))
                                    .child(if is_copied { "✓ 已复制" } else { "复制代码" }),
                            ),
                    )
                    .child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)))
                    .child(
                        div()
                            .w_full()
                            .px(px(12.0))
                            .py(px(9.0))
                            .text_size(px(12.0))
                            .line_height(px(18.5))
                            .text_color(rgb(t.text_primary))
                            .child(code_el),
                    )
                    .into_any_element()
            }
            RichNode::DisplayMath { latex } => {
                let seg_start = self.preview_text_cursor;
                let seg_end = seg_start + latex.len() + 6;
                self.preview_text_cursor = seg_end;
                let math_selected = self
                    .current_preview_sel
                    .as_ref()
                    .is_some_and(|sel| sel.start < seg_end && sel.end > seg_start);
                let is_dark = self.dark;
                self.ensure_formula(
                    ix,
                    latex.clone(),
                    true,
                    scale_factor,
                    is_dark,
                    is_single_math,
                    cx,
                );
                let key = typst_engine::formula_key(latex, true, scale_factor, is_dark);
                let entry = self.formulas.get(&key).cloned();
                let err = self.formula_errors.get(&key).cloned();
                self.render_display_math_card(
                    ix,
                    node_idx,
                    latex,
                    scale_factor,
                    entry.as_ref(),
                    err.as_ref(),
                    math_selected,
                    t,
                    cx,
                )
            }
            RichNode::Image {
                alt,
                src,
                width_hint,
            } => {
                self.preview_text_cursor += alt.len() + src.len() + 5;
                self.render_image_card(
                    ix,
                    node_idx,
                    alt,
                    src,
                    *width_hint,
                    scale_factor,
                    t,
                    cx,
                )
            }
            RichNode::Table { headers, rows } => {
                let (tbl_sz, tbl_lh) = tm.table_metrics();
                let hdr_lh = (tbl_lh - 0.5).max(16.0);
                let col_count = headers
                    .len()
                    .max(rows.iter().map(|r| r.len()).max().unwrap_or(0))
                    .max(1);
                let total_rows = rows.len() + usize::from(!headers.is_empty());
                let is_copied = self
                    .copied_table_block
                    .is_some_and(|(b, at)| b == ix && at.elapsed() < Duration::from_secs(2));
                let raw_source = if self.active_block == Some(ix) {
                    self.input.read(cx).value().to_string()
                } else {
                    self.doc.edit_text(ix)
                };
                let copy_payload = table_markdown_for_copy(&raw_source, headers, rows);
                let copy_uid = (ix << 4) ^ node_idx;

                let mut tbl = div()
                    .w_full()
                    .rounded(px(7.0))
                    .border_1()
                    .border_color(rgb(t.border_hairline))
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    // 表格非编辑态顶部工具栏：左元信息 + 右上角「复制表格」按钮
                    .child(
                        div()
                            .h(px(28.0))
                            .px(px(10.0))
                            .bg(rgb(t.bg_code_header))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(8.0))
                                    .child(
                                        div()
                                            .text_size(px(10.5))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(t.accent_bar))
                                            .child("表格"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(10.0))
                                            .text_color(rgb(t.text_muted))
                                            .child(format!("{total_rows} 行 × {col_count} 列")),
                                    ),
                            )
                            .child(
                                div()
                                    .id(("copy-table", copy_uid))
                                    .h(px(20.0))
                                    .px(px(8.0))
                                    .flex()
                                    .items_center()
                                    .rounded(px(4.0))
                                    .bg(rgb(if is_copied {
                                        t.emerald_soft_bg
                                    } else {
                                        t.bg_elevated
                                    }))
                                    .text_size(px(10.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(if is_copied {
                                        t.emerald
                                    } else {
                                        t.text_secondary
                                    }))
                                    .cursor_pointer()
                                    .hover(move |s| s.bg(rgb(t.bg_hover)))
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|_this, _ev: &MouseDownEvent, _window, cx| {
                                            cx.stop_propagation();
                                        }),
                                    )
                                    .on_click(cx.listener(
                                        move |this, _ev: &ClickEvent, _window, cx| {
                                            cx.stop_propagation();
                                            cx.write_to_clipboard(ClipboardItem::new_string(
                                                copy_payload.clone(),
                                            ));
                                            this.copied_table_block = Some((ix, Instant::now()));
                                            this.show_toast("✓ 已复制表格 Markdown 到剪贴板", false);
                                            cx.notify();
                                        },
                                    ))
                                    .child(if is_copied { "✓ 已复制" } else { "复制表格" }),
                            ),
                    )
                    .child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)));

                let mut wrote_row = false;
                if !headers.is_empty() {
                    let mut hrow = div()
                        .w_full()
                        .flex()
                        .flex_row()
                        .bg(rgb(t.bg_table_header));
                    for ci in 0..col_count {
                        if ci > 0 {
                            self.preview_text_cursor += 1;
                            hrow = hrow.child(div().w(px(1.0)).bg(rgb(t.border_hairline)));
                        }
                        let cell_el: AnyElement = if let Some(cell) = headers.get(ci) {
                            self.render_inline_items(
                                ix,
                                (node_idx << 8) ^ ci,
                                cell,
                                tbl_sz,
                                hdr_lh,
                                FontWeight::SEMIBOLD,
                                t.text_primary,
                                scale_factor,
                                t,
                                cx,
                            )
                        } else {
                            div().into_any_element()
                        };
                        hrow = hrow.child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .px(px(10.0))
                                .py(px(6.0))
                                .child(cell_el),
                        );
                    }
                    tbl = tbl.child(hrow);
                    wrote_row = true;
                }

                for (ri, row) in rows.iter().enumerate() {
                    if wrote_row {
                        self.preview_text_cursor += 1;
                    }
                    if !headers.is_empty() || ri > 0 {
                        tbl = tbl.child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)));
                    }
                    let row_bg = if ri % 2 == 1 {
                        t.bg_table_alt
                    } else {
                        t.bg_canvas
                    };
                    let mut rdiv = div().w_full().flex().flex_row().bg(rgb(row_bg));
                    for ci in 0..col_count {
                        if ci > 0 {
                            self.preview_text_cursor += 1;
                            rdiv = rdiv.child(div().w(px(1.0)).bg(rgb(t.border_hairline)));
                        }
                        let cell_el: AnyElement = if let Some(cell) = row.get(ci) {
                            self.render_inline_items(
                                ix,
                                (node_idx << 8) ^ ((ri + 1) << 4) ^ ci,
                                cell,
                                tbl_sz,
                                tbl_lh,
                                body_weight,
                                t.text_secondary,
                                scale_factor,
                                t,
                                cx,
                            )
                        } else {
                            div().into_any_element()
                        };
                        rdiv = rdiv.child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .px(px(10.0))
                                .py(px(5.5))
                                .child(cell_el),
                        );
                    }
                    tbl = tbl.child(rdiv);
                    wrote_row = true;
                }
                tbl.into_any_element()
            }
            RichNode::Rule => {
                self.preview_text_cursor += 3;
                div()
                    .w_full()
                    .py(px(8.0))
                    .child(div().h(px(1.0)).w_full().bg(rgb(t.border_subtle)))
                    .into_any_element()
            }
        }
    }

    /// 渲染一段行内元素：
    /// - 无行内公式时合并为单个 `StyledText::with_highlights`，走 GPUI 原生整段自动换行；
    /// - 含行内公式时用 `flex_wrap` 混排（并将长文本按词/字边界切块，确保围绕公式平滑折行）。
    #[allow(clippy::too_many_arguments)]
    fn render_inline_items(
        &mut self,
        ix: usize,
        sub_seed: usize,
        items: &[InlineItem],
        base_size: f32,
        line_h: f32,
        base_weight: FontWeight,
        base_color: u32,
        scale_factor: f32,
        t: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let has_embedded = items
            .iter()
            .any(|item| matches!(item, InlineItem::Math { .. } | InlineItem::Image { .. }));

        if !has_embedded {
            let mut full_text = String::new();
            let mut highlights: Vec<(Range<usize>, HighlightStyle)> = Vec::new();
            for item in items {
                if let InlineItem::Text { text, style } = item {
                    let start = full_text.len();
                    full_text.push_str(text);
                    let end = full_text.len();
                    if start < end {
                        if let Some(hl) = span_highlight(*style, base_weight, t) {
                            highlights.push((start..end, hl));
                        }
                    }
                }
            }
            let seg_start = self.preview_text_cursor;
            let seg_end = seg_start + full_text.len();
            self.preview_text_cursor = seg_end;
            if let Some(ref sel) = self.current_preview_sel {
                let ov_s = sel.start.max(seg_start);
                let ov_e = sel.end.min(seg_end);
                if ov_s < ov_e {
                    let local_sel = (ov_s - seg_start)..(ov_e - seg_start);
                    highlights = merge_text_selection_highlight(&full_text, highlights, local_sel, t);
                }
            }
            let styled = if highlights.is_empty() {
                StyledText::new(full_text)
            } else {
                StyledText::new(full_text).with_highlights(highlights)
            };
            return div()
                .w_full()
                .text_size(px(base_size))
                .line_height(px(line_h))
                .font_weight(base_weight)
                .text_color(rgb(base_color))
                .child(styled)
                .into_any_element();
        }

        // 含行内公式的段落：使用 flex_wrap 混排，并切分长文本防止单块过宽撑破折行。
        let mut flow = div()
            .w_full()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap_y(px(3.0));

        for (item_i, item) in items.iter().enumerate() {
            match item {
                InlineItem::Text { text, style } => {
                    let chunk_chars = if base_size <= 13.0 { 8 } else { 18 };
                    for chunk in split_wrap_chunks(text, chunk_chars) {
                        let c_start = self.preview_text_cursor;
                        let c_end = c_start + chunk.len();
                        self.preview_text_cursor = c_end;
                        let local_sel = self.current_preview_sel.as_ref().and_then(|sel| {
                            let ov_s = sel.start.max(c_start);
                            let ov_e = sel.end.min(c_end);
                            (ov_s < ov_e).then_some((ov_s - c_start)..(ov_e - c_start))
                        });
                        flow = flow.child(render_inline_text_span(
                            chunk,
                            *style,
                            base_size,
                            base_weight,
                            base_color,
                            local_sel,
                            t,
                        ));
                    }
                }
                InlineItem::Math { latex, display } => {
                    let token_len = if *display {
                        latex.len() + 4
                    } else {
                        latex.len() + 2
                    };
                    let m_start = self.preview_text_cursor;
                    let m_end = m_start + token_len;
                    self.preview_text_cursor = m_end;
                    let math_sel = self
                        .current_preview_sel
                        .as_ref()
                        .is_some_and(|sel| sel.start < m_end && sel.end > m_start);

                    let is_dark = self.dark;
                    self.ensure_formula(
                        ix,
                        latex.clone(),
                        *display,
                        scale_factor,
                        is_dark,
                        false,
                        cx,
                    );
                    let key = typst_engine::formula_key(latex, *display, scale_factor, is_dark);
                    let entry = self.formulas.get(&key).cloned();
                    let err = self.formula_errors.get(&key).cloned();
                    let zoom_latex = latex.clone();
                    let uid = (ix << 10) ^ (sub_seed << 4) ^ item_i;

                    let math_el: AnyElement = if let Some(entry) = entry {
                        let mut chip = div()
                            .id(("inline-math", uid))
                            .px(px(3.0))
                            .py(px(1.0))
                            .rounded(px(4.0))
                            .cursor_pointer()
                            .hover(move |s| s.bg(rgb(t.accent_soft_bg)))
                            .on_click(cx.listener(
                                move |this, ev: &ClickEvent, window, cx| {
                                    if ev.click_count() >= 2 || ev.modifiers().shift {
                                        cx.stop_propagation();
                                        let sf = window.scale_factor().clamp(1.0, 4.0);
                                        this.open_formula_modal(ix, zoom_latex.clone(), sf, cx);
                                    }
                                },
                            ))
                            .child(
                                img(entry.image)
                                    .w(px(entry.logical_w))
                                    .h(px(entry.logical_h)),
                            );
                        if math_sel {
                            chip = chip.bg(rgb(selection_highlight_bg(t)));
                        }
                        chip.into_any_element()
                    } else if let Some(message) = err {
                        div()
                            .px(px(5.0))
                            .py(px(1.0))
                            .rounded(px(4.0))
                            .bg(rgb(t.danger_bg))
                            .text_size(px(11.0))
                            .text_color(rgb(t.danger))
                            .child(format!("⚠ {latex} ({message})"))
                            .into_any_element()
                    } else {
                        div()
                            .px(px(5.0))
                            .py(px(1.0))
                            .rounded(px(4.0))
                            .bg(rgb(if math_sel {
                                selection_highlight_bg(t)
                            } else {
                                t.bg_math_card
                            }))
                            .text_size(px(12.0))
                            .text_color(rgb(t.accent_bar))
                            .child(format!("${latex}$"))
                            .into_any_element()
                    };
                    flow = flow.child(math_el);
                }
                InlineItem::Image {
                    alt,
                    src,
                    width_hint,
                } => {
                    self.preview_text_cursor += alt.len() + src.len() + 5;
                    let img_card = self.render_image_card(
                        ix,
                        (sub_seed << 4) ^ item_i,
                        alt,
                        src,
                        *width_hint,
                        scale_factor,
                        t,
                        cx,
                    );
                    flow = flow.child(div().w_full().pt(px(4.0)).child(img_card));
                }
            }
        }
        flow.into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn render_display_math_card(
        &self,
        ix: usize,
        node_idx: usize,
        latex: &str,
        scale_factor: f32,
        entry: Option<&FormulaEntry>,
        error: Option<&String>,
        selected: bool,
        t: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if latex.trim().is_empty() {
            return div()
                .w_full()
                .px(px(14.0))
                .py(px(14.0))
                .rounded(px(9.0))
                .border_1()
                .border_color(rgb(if selected { t.accent } else { t.border_hairline }))
                .bg(rgb(if selected {
                    t.accent_soft_bg
                } else {
                    t.bg_math_card
                }))
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(12.0))
                .italic()
                .text_color(rgb(t.text_muted))
                .child("∑ 空白公式块 — 点击在 $$ 之间输入 LaTeX / Typst 数学公式…")
                .into_any_element();
        }
        if let Some(message) = error {
            return div()
                .w_full()
                .p(px(12.0))
                .rounded(px(8.0))
                .border_1()
                .border_color(rgb(t.danger))
                .bg(rgb(t.danger_bg))
                .flex()
                .flex_col()
                .gap(px(4.0))
                .child(
                    div()
                        .text_size(px(11.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(t.danger))
                        .child(format!("⚠ Typst / MiTeX 语法降级保护（零 Panic）— {message}")),
                )
                .child(
                    div()
                        .text_size(px(12.0))
                        .text_color(rgb(t.text_primary))
                        .child(format!("$$\n{latex}\n$$")),
                )
                .into_any_element();
        }

        let uid = (ix << 6) ^ node_idx;
        let zoom_latex = latex.to_owned();
        let copy_latex = latex.to_owned();

        let body: AnyElement = if let Some(entry) = entry {
            img(entry.image.clone())
                .w(px(entry.logical_w))
                .h(px(entry.logical_h))
                .into_any_element()
        } else {
            div()
                .py(px(12.0))
                .text_size(px(12.5))
                .text_color(rgb(t.accent_bar))
                .child(format!("∑ 正在编译公式… {latex}"))
                .into_any_element()
        };

        div()
            .w_full()
            .px(px(14.0))
            .py(px(10.0))
            .rounded(px(9.0))
            .border_1()
            .border_color(rgb(if selected { t.accent } else { t.border_hairline }))
            .bg(rgb(if selected {
                t.accent_soft_bg
            } else {
                t.bg_math_card
            }))
            .flex()
            .flex_col()
            .gap(px(4.0))
            // 卡片右上角工具胶囊：一键 2x 放大 & 复制 LaTeX
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(9.5))
                            .text_color(rgb(t.text_muted))
                            .child(if let Some(e) = entry {
                                format!(
                                    "Typst · BGRA8 · {}×{}px",
                                    e.pixel_w, e.pixel_h
                                )
                            } else {
                                "Typst Async Queue".to_owned()
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .id(("math-copy", uid))
                                    .px(px(7.0))
                                    .py(px(1.5))
                                    .rounded(px(4.0))
                                    .bg(rgb(t.bg_elevated))
                                    .text_size(px(10.0))
                                    .text_color(rgb(t.text_secondary))
                                    .cursor_pointer()
                                    .hover(move |s| s.bg(rgb(t.bg_hover)))
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|_this, _ev: &MouseDownEvent, _window, cx| {
                                            cx.stop_propagation();
                                        }),
                                    )
                                    .on_click(cx.listener(
                                        move |this, _ev: &ClickEvent, _window, cx| {
                                            cx.stop_propagation();
                                            cx.write_to_clipboard(ClipboardItem::new_string(
                                                copy_latex.clone(),
                                            ));
                                            this.show_toast("✓ 已复制 LaTeX 源码", false);
                                            cx.notify();
                                        },
                                    ))
                                    .child("复制"),
                            )
                            .child(
                                div()
                                    .id(("math-zoom", uid))
                                    .px(px(7.0))
                                    .py(px(1.5))
                                    .rounded(px(4.0))
                                    .bg(rgb(t.accent_soft_bg))
                                    .text_size(px(10.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(t.accent_bar))
                                    .cursor_pointer()
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|_this, _ev: &MouseDownEvent, _window, cx| {
                                            cx.stop_propagation();
                                        }),
                                    )
                                    .on_click(cx.listener(
                                        move |this, _ev: &ClickEvent, _window, cx| {
                                            cx.stop_propagation();
                                            this.open_formula_modal(
                                                ix,
                                                zoom_latex.clone(),
                                                scale_factor,
                                                cx,
                                            );
                                        },
                                    ))
                                    .child("🔍 2x 放大"),
                            ),
                    ),
            )
            // 公式主体居中展示
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .py(px(4.0))
                    .child(body),
            )
            .into_any_element()
    }

    /// 渲染渐进式图片卡片：
    /// - Stage 0 零解码尺寸占位（0-CLS 无跳动） -> Stage 1 128px 渐进预览 -> Stage 2 Bicubic 高清 BGRA；
    /// - 支持双击或点「🔍 放大」打开 2400px 高清原图灯箱，路径缺失时提供「重试」与「编辑路径」。
    #[allow(clippy::too_many_arguments)]
    fn render_image_card(
        &mut self,
        ix: usize,
        node_idx: usize,
        alt: &str,
        raw_src: &str,
        width_hint: Option<f32>,
        scale_factor: f32,
        t: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.ensure_image(ix, raw_src, scale_factor, false, cx);

        let (_source, mkey, key, _target_px_w) = self.resolve_image_keys(raw_src, scale_factor);
        let entry = self.images.get(&key).cloned();
        let meta = self.image_metas.get(&mkey).cloned();
        let err = self.image_errors.get(&key).cloned();
        let (col_max_w, col_max_h) = self.image_column_limits();
        let uid = (ix << 8) ^ node_idx;

        let display_name = if !alt.trim().is_empty() {
            truncate(alt.trim(), 36)
        } else {
            let tail = raw_src
                .rsplit(['\\', '/'])
                .next()
                .unwrap_or(raw_src);
            truncate(tail, 36)
        };
        let copy_src = raw_src.to_owned();
        let zoom_alt = alt.to_owned();
        let zoom_src = raw_src.to_owned();

        // 失败 / 离线外链降级卡片（不阻塞主线程，支持一键重试或直接编辑路径）
        if let Some(err_msg) = err {
            let retry_src = raw_src.to_owned();
            return div()
                .w_full()
                .rounded(px(8.0))
                .border_1()
                .border_color(rgb(t.border_subtle))
                .bg(rgb(t.bg_code_card))
                .px(px(12.0))
                .py(px(10.0))
                .flex()
                .flex_col()
                .gap(px(6.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.0))
                                .child(pill_badge("IMAGE", t.amber, t.amber_soft_bg))
                                .child(
                                    div()
                                        .text_size(px(11.5))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(t.text_primary))
                                        .child(display_name),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.0))
                                .child(
                                    div()
                                        .id(("img-retry", uid))
                                        .px(px(7.0))
                                        .py(px(1.5))
                                        .rounded(px(4.0))
                                        .bg(rgb(t.bg_elevated))
                                        .border_1()
                                        .border_color(rgb(t.border_hairline))
                                        .text_size(px(10.0))
                                        .text_color(rgb(t.text_secondary))
                                        .cursor_pointer()
                                        .hover(move |s| s.bg(rgb(t.bg_hover)))
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(|_this, _ev: &MouseDownEvent, _window, cx| {
                                                cx.stop_propagation();
                                            }),
                                        )
                                        .on_click(cx.listener(
                                            move |this, _ev: &ClickEvent, _window, cx| {
                                                cx.stop_propagation();
                                                let sf = this.last_scale_factor;
                                                let (src_obj, mk, k, _) =
                                                    this.resolve_image_keys(&retry_src, sf);
                                                this.image_errors.remove(&k);
                                                this.image_metas.remove(&mk);
                                                this.images.pop(&k);
                                                image_engine::invalidate_source_cache(&src_obj);
                                                this.ensure_image(ix, &retry_src, sf, false, cx);
                                                cx.notify();
                                            },
                                        ))
                                        .child("重试"),
                                )
                                .child(
                                    div()
                                        .id(("img-edit-err", uid))
                                        .px(px(7.0))
                                        .py(px(1.5))
                                        .rounded(px(4.0))
                                        .bg(rgb(t.accent_soft_bg))
                                        .text_size(px(10.0))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(t.accent_bar))
                                        .cursor_pointer()
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(|_this, _ev: &MouseDownEvent, _window, cx| {
                                                cx.stop_propagation();
                                            }),
                                        )
                                        .on_click(cx.listener(
                                            move |this, _ev: &ClickEvent, window, cx| {
                                                cx.stop_propagation();
                                                this.activate_block(ix, window, cx);
                                            },
                                        ))
                                        .child("编辑路径"),
                                ),
                        ),
                )
                .child(
                    div()
                        .text_size(px(11.0))
                        .text_color(rgb(t.danger))
                        .child(truncate(&err_msg, 120)),
                )
                .child(
                    div()
                        .text_size(px(10.5))
                        .text_color(rgb(t.text_muted))
                        .child(truncate(raw_src, 110)),
                )
                .into_any_element();
        }

        let (meta_badge, status_pill) = if let Some(ref e) = entry {
            let info = format!(
                "{} · {}×{} · {}",
                e.format_label,
                e.orig_w,
                e.orig_h,
                image_engine::format_bytes(e.file_bytes)
            );
            let pill = match e.quality {
                ImageQuality::Preview => pill_badge("LQIP 渐进预览…", t.amber, t.amber_soft_bg),
                ImageQuality::Full => pill_badge("HD · BGRA8", t.emerald, t.emerald_soft_bg),
            };
            (info, pill)
        } else if let Some(ref m) = meta {
            let info = format!(
                "{} · {}×{} · {}",
                m.format_label,
                m.orig_w,
                m.orig_h,
                image_engine::format_bytes(m.file_bytes)
            );
            (info, pill_badge("渐进解码中…", t.accent_bar, t.accent_soft_bg))
        } else {
            let is_remote = raw_src.starts_with("http://")
                || raw_src.starts_with("https://")
                || raw_src.starts_with("//");
            if is_remote {
                (
                    "拉取远程网络图片…".to_owned(),
                    pill_badge("FETCHING", t.accent_bar, t.accent_soft_bg),
                )
            } else {
                (
                    "探测图片尺寸…".to_owned(),
                    pill_badge("LOADING", t.text_muted, t.bg_elevated),
                )
            }
        };

        let stage_el: AnyElement = if let Some(e) = entry {
            let (lw, lh) = image_engine::compute_logical_size(
                e.orig_w,
                e.orig_h,
                col_max_w,
                col_max_h,
                width_hint,
            );
            let dbl_alt = alt.to_owned();
            let dbl_src = raw_src.to_owned();
            div()
                .id(("img-stage", uid))
                .w(px(lw))
                .h(px(lh))
                .rounded(px(6.0))
                .overflow_hidden()
                .cursor_pointer()
                .on_click(cx.listener(move |this, ev: &ClickEvent, _window, cx| {
                    if ev.click_count() >= 2 || ev.modifiers().shift {
                        cx.stop_propagation();
                        this.open_image_modal(ix, dbl_alt.clone(), dbl_src.clone(), cx);
                    }
                }))
                .child(img(e.image).w(px(lw)).h(px(lh)).rounded(px(6.0)))
                .into_any_element()
        } else if let Some(m) = meta {
            let (lw, lh) = image_engine::compute_logical_size(
                m.orig_w,
                m.orig_h,
                col_max_w,
                col_max_h,
                width_hint,
            );
            div()
                .w(px(lw))
                .h(px(lh))
                .rounded(px(6.0))
                .border_1()
                .border_color(rgb(t.border_hairline))
                .bg(rgb(t.bg_elevated))
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(4.0))
                .child(
                    div()
                        .text_size(px(12.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(t.accent_bar))
                        .child("⚡ 0-CLS 精确占位 · 正在渐进解码…"),
                )
                .child(
                    div()
                        .text_size(px(10.5))
                        .text_color(rgb(t.text_muted))
                        .child(format!("{}×{} · {}", m.orig_w, m.orig_h, m.format_label)),
                )
                .into_any_element()
        } else {
            let is_remote = raw_src.starts_with("http://")
                || raw_src.starts_with("https://")
                || raw_src.starts_with("//");
            let wait_msg = if is_remote {
                format!("正在拉取远程网络图片：{} …", display_name)
            } else {
                format!("正在零解码探测图片尺寸：{} …", display_name)
            };
            div()
                .w_full()
                .h(px(180.0))
                .rounded(px(6.0))
                .border_1()
                .border_color(rgb(t.border_hairline))
                .bg(rgb(t.bg_elevated))
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(11.5))
                .text_color(rgb(t.text_muted))
                .child(wait_msg)
                .into_any_element()
        };

        div()
            .w_full()
            .rounded(px(9.0))
            .border_1()
            .border_color(rgb(t.border_hairline))
            .bg(rgb(t.bg_math_card))
            .px(px(12.0))
            .py(px(8.0))
            .flex()
            .flex_col()
            .gap(px(6.0))
            // 图片顶栏：标题 + 格式分辨率 + 渐进状态 + 复制路径/高清放大
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .child(status_pill)
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(t.text_primary))
                                    .child(display_name),
                            )
                            .child(
                                div()
                                    .text_size(px(10.0))
                                    .text_color(rgb(t.text_muted))
                                    .child(meta_badge),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .id(("img-copy-path", uid))
                                    .px(px(7.0))
                                    .py(px(1.5))
                                    .rounded(px(4.0))
                                    .bg(rgb(t.bg_elevated))
                                    .text_size(px(10.0))
                                    .text_color(rgb(t.text_secondary))
                                    .cursor_pointer()
                                    .hover(move |s| s.bg(rgb(t.bg_hover)))
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|_this, _ev: &MouseDownEvent, _window, cx| {
                                            cx.stop_propagation();
                                        }),
                                    )
                                    .on_click(cx.listener(
                                        move |this, _ev: &ClickEvent, _window, cx| {
                                            cx.stop_propagation();
                                            cx.write_to_clipboard(ClipboardItem::new_string(
                                                copy_src.clone(),
                                            ));
                                            this.show_toast("✓ 已复制图片路径到剪贴板", false);
                                            cx.notify();
                                        },
                                    ))
                                    .child("复制路径"),
                            )
                            .child(
                                div()
                                    .id(("img-zoom", uid))
                                    .px(px(7.0))
                                    .py(px(1.5))
                                    .rounded(px(4.0))
                                    .bg(rgb(t.accent_soft_bg))
                                    .text_size(px(10.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(t.accent_bar))
                                    .cursor_pointer()
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|_this, _ev: &MouseDownEvent, _window, cx| {
                                            cx.stop_propagation();
                                        }),
                                    )
                                    .on_click(cx.listener(
                                        move |this, _ev: &ClickEvent, _window, cx| {
                                            cx.stop_propagation();
                                            this.open_image_modal(
                                                ix,
                                                zoom_alt.clone(),
                                                zoom_src.clone(),
                                                cx,
                                            );
                                        },
                                    ))
                                    .child("🔍 放大"),
                            ),
                    ),
            )
            // 图片居中展示舞台
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(stage_el),
            )
            .into_any_element()
    }

    // ---------------------------------------------------------------- 2x 公式灯箱与帮助浮层

    fn formula_modal_overlay(&self, modal: &FormulaModalState, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme();
        let copy_latex = modal.latex.clone();
        let edit_ix = modal.block_ix;
        let timing_label = if modal.error.is_some() {
            "Render Failed".to_owned()
        } else {
            match (modal.compile_ms, modal.cache_hit) {
                (Some(ms), true) => format!("LRU Hit · {ms:.3}ms"),
                (Some(ms), false) => format!("Cold 4x · {ms:.2}ms"),
                (None, _) => "Rendering…".to_owned(),
            }
        };
        let stage_body: AnyElement = if modal.loading {
            div()
                .text_size(px(13.0))
                .text_color(rgb(t.accent_bar))
                .child("正在以 4x 超采样光栅化高分公式…")
                .into_any_element()
        } else if let Some(err) = &modal.error {
            div()
                .p(px(12.0))
                .rounded(px(6.0))
                .bg(rgb(t.danger_bg))
                .text_size(px(12.0))
                .text_color(rgb(t.danger))
                .child(format!("渲染失败: {err}"))
                .into_any_element()
        } else if let Some(entry) = &modal.entry {
            img(entry.image.clone())
                .w(px(entry.logical_w))
                .h(px(entry.logical_h))
                .into_any_element()
        } else {
            div().into_any_element()
        };

        div()
            .id("formula-modal-backdrop")
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .bg(rgba(t.backdrop_rgba))
            .flex()
            .items_center()
            .justify_center()
            .p(px(24.0))
            .on_click(cx.listener(|this, _ev: &ClickEvent, window, cx| {
                this.formula_modal = None;
                this.focus_handle.focus(window, cx);
                cx.notify();
            }))
            .child(
                div()
                    .id("formula-modal-card")
                    .w(px(680.0))
                    .max_w_full()
                    .rounded(px(12.0))
                    .border_1()
                    .border_color(rgb(t.border_subtle))
                    .bg(rgb(t.bg_elevated))
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .on_click(cx.listener(|_this, _ev: &ClickEvent, _window, cx| {
                        cx.stop_propagation();
                    }))
                    // 顶栏
                    .child(
                        div()
                            .h(px(40.0))
                            .px(px(16.0))
                            .bg(rgb(t.bg_frame))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(8.0))
                                    .child(pill_badge(
                                        "BGRA8 VERIFIED · 2x RETINA",
                                        t.emerald,
                                        t.emerald_soft_bg,
                                    ))
                                    .child(
                                        div()
                                            .text_size(px(11.0))
                                            .text_color(rgb(t.text_muted))
                                            .child(format!(
                                                "scale {:.1}x · {timing_label}",
                                                modal.scale_factor * 4.0
                                            )),
                                    ),
                            )
                            .child(
                                div()
                                    .id("modal-close-btn")
                                    .w(px(24.0))
                                    .h(px(24.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded(px(5.0))
                                    .text_size(px(13.0))
                                    .text_color(rgb(t.text_secondary))
                                    .cursor_pointer()
                                    .hover(move |s| s.bg(rgb(t.bg_hover)))
                                    .on_click(cx.listener(
                                        |this, _ev: &ClickEvent, window, cx| {
                                            this.formula_modal = None;
                                            this.focus_handle.focus(window, cx);
                                            cx.notify();
                                        },
                                    ))
                                    .child("✕"),
                            ),
                    )
                    .child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)))
                    // 高分预览舞台
                    .child(
                        div()
                            .w_full()
                            .min_h(px(200.0))
                            .p(px(28.0))
                            .bg(rgb(t.bg_canvas))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(stage_body),
                    )
                    .child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)))
                    // 底栏：源码 + 管线追踪 + 动作按钮
                    .child(
                        div()
                            .p(px(14.0))
                            .bg(rgb(t.bg_sidebar))
                            .flex()
                            .flex_col()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .p(px(8.0))
                                    .rounded(px(6.0))
                                    .bg(rgb(t.bg_code_card))
                                    .border_1()
                                    .border_color(rgb(t.border_hairline))
                                    .text_size(px(11.5))
                                    .text_color(rgb(t.text_primary))
                                    .child(modal.latex.clone()),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
                                            .text_size(px(10.5))
                                            .text_color(rgb(t.text_muted))
                                            .child("mitex → typst::compile → tiny_skia → px.swap(0, 2) · 零锯齿"),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .gap(px(8.0))
                                            .child(
                                                div()
                                                    .id("modal-copy-latex")
                                                    .h(px(26.0))
                                                    .px(px(10.0))
                                                    .flex()
                                                    .items_center()
                                                    .rounded(px(5.0))
                                                    .border_1()
                                                    .border_color(rgb(t.border_subtle))
                                                    .bg(rgb(t.bg_elevated))
                                                    .text_size(px(11.0))
                                                    .text_color(rgb(t.text_primary))
                                                    .cursor_pointer()
                                                    .hover(move |s| s.bg(rgb(t.bg_hover)))
                                                    .on_click(cx.listener(
                                                        move |this, _ev: &ClickEvent, _window, cx| {
                                                            cx.write_to_clipboard(
                                                                ClipboardItem::new_string(
                                                                    copy_latex.clone(),
                                                                ),
                                                            );
                                                            this.show_toast("✓ 已复制 LaTeX 源码", false);
                                                            cx.notify();
                                                        },
                                                    ))
                                                    .child("复制 LaTeX"),
                                            )
                                            .child(
                                                div()
                                                    .id("modal-edit-block")
                                                    .h(px(26.0))
                                                    .px(px(10.0))
                                                    .flex()
                                                    .items_center()
                                                    .rounded(px(5.0))
                                                    .bg(rgb(t.accent))
                                                    .text_size(px(11.0))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(rgb(0xFFFF_FFFF))
                                                    .cursor_pointer()
                                                    .on_click(cx.listener(
                                                        move |this, _ev: &ClickEvent, window, cx| {
                                                            this.formula_modal = None;
                                                            this.activate_block(edit_ix, window, cx);
                                                        },
                                                    ))
                                                    .child("编辑源码"),
                                            ),
                                    ),
                            ),
                    ),
            )
    }

    fn image_modal_overlay(&self, modal: &ImageModalState, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme();
        let copy_src = modal.raw_src.clone();
        let edit_ix = modal.block_ix;
        let title_label = if !modal.alt.trim().is_empty() {
            truncate(modal.alt.trim(), 40)
        } else {
            truncate(
                modal
                    .raw_src
                    .rsplit(['\\', '/'])
                    .next()
                    .unwrap_or(&modal.raw_src),
                40,
            )
        };

        let meta_info = if let Some(ref e) = modal.entry {
            format!(
                "{} · {}×{} · {} · {:.1}ms",
                e.format_label,
                e.orig_w,
                e.orig_h,
                image_engine::format_bytes(e.file_bytes),
                e.decode_ms
            )
        } else if modal.loading {
            "正在按原图高分辨率解码…".to_owned()
        } else {
            "加载失败".to_owned()
        };

        let stage_body: AnyElement = if let Some(ref e) = modal.entry {
            let (lw, lh) =
                image_engine::compute_logical_size(e.orig_w, e.orig_h, 880.0, 520.0, None);
            img(e.image.clone())
                .w(px(lw))
                .h(px(lh))
                .rounded(px(6.0))
                .into_any_element()
        } else if let Some(ref err) = modal.error {
            div()
                .p(px(12.0))
                .rounded(px(6.0))
                .bg(rgb(t.danger_bg))
                .text_size(px(12.0))
                .text_color(rgb(t.danger))
                .child(format!("图片加载失败: {err}"))
                .into_any_element()
        } else {
            div()
                .text_size(px(13.0))
                .text_color(rgb(t.accent_bar))
                .child("正在后台零拷贝解码高清原图…")
                .into_any_element()
        };

        div()
            .id("image-modal-backdrop")
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .bg(rgba(t.backdrop_rgba))
            .flex()
            .items_center()
            .justify_center()
            .p(px(24.0))
            .on_click(cx.listener(|this, _ev: &ClickEvent, window, cx| {
                this.image_modal = None;
                this.focus_handle.focus(window, cx);
                cx.notify();
            }))
            .child(
                div()
                    .id("image-modal-card")
                    .w(px(940.0))
                    .max_w_full()
                    .rounded(px(12.0))
                    .border_1()
                    .border_color(rgb(t.border_subtle))
                    .bg(rgb(t.bg_elevated))
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .on_click(cx.listener(|_this, _ev: &ClickEvent, _window, cx| {
                        cx.stop_propagation();
                    }))
                    .child(
                        div()
                            .h(px(40.0))
                            .px(px(16.0))
                            .bg(rgb(t.bg_frame))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(8.0))
                                    .child(pill_badge("IMAGE LIGHTBOX · BGRA8", t.emerald, t.emerald_soft_bg))
                                    .child(
                                        div()
                                            .text_size(px(12.0))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(t.text_primary))
                                            .child(title_label),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.0))
                                            .text_color(rgb(t.text_muted))
                                            .child(meta_info),
                                    ),
                            )
                            .child(
                                div()
                                    .id("img-modal-close")
                                    .px(px(8.0))
                                    .py(px(3.0))
                                    .rounded(px(5.0))
                                    .bg(rgb(t.bg_elevated))
                                    .text_size(px(11.0))
                                    .text_color(rgb(t.text_secondary))
                                    .cursor_pointer()
                                    .hover(move |s| s.bg(rgb(t.bg_hover)))
                                    .on_click(cx.listener(|this, _ev: &ClickEvent, window, cx| {
                                        this.image_modal = None;
                                        this.focus_handle.focus(window, cx);
                                        cx.notify();
                                    }))
                                    .child("关闭 (Esc)"),
                            ),
                    )
                    .child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)))
                    .child(
                        div()
                            .w_full()
                            .min_h(px(260.0))
                            .p(px(20.0))
                            .bg(rgb(t.bg_canvas))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(stage_body),
                    )
                    .child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)))
                    .child(
                        div()
                            .px(px(16.0))
                            .py(px(10.0))
                            .bg(rgb(t.bg_sidebar))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(12.0))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_size(px(11.0))
                                    .text_color(rgb(t.text_muted))
                                    .child(truncate(&modal.raw_src, 96)),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .gap(px(8.0))
                                    .child(
                                        div()
                                            .id("img-modal-copy")
                                            .h(px(26.0))
                                            .px(px(10.0))
                                            .flex()
                                            .items_center()
                                            .rounded(px(5.0))
                                            .bg(rgb(t.bg_elevated))
                                            .border_1()
                                            .border_color(rgb(t.border_hairline))
                                            .text_size(px(11.0))
                                            .text_color(rgb(t.text_primary))
                                            .cursor_pointer()
                                            .hover(move |s| s.bg(rgb(t.bg_hover)))
                                            .on_click(cx.listener(
                                                move |this, _ev: &ClickEvent, _window, cx| {
                                                    cx.write_to_clipboard(ClipboardItem::new_string(
                                                        copy_src.clone(),
                                                    ));
                                                    this.show_toast("✓ 已复制图片路径", false);
                                                    cx.notify();
                                                },
                                            ))
                                            .child("复制路径"),
                                    )
                                    .child(
                                        div()
                                            .id("img-modal-edit")
                                            .h(px(26.0))
                                            .px(px(10.0))
                                            .flex()
                                            .items_center()
                                            .rounded(px(5.0))
                                            .bg(rgb(t.accent))
                                            .text_size(px(11.0))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(0xFFFF_FFFF))
                                            .cursor_pointer()
                                            .on_click(cx.listener(
                                                move |this, _ev: &ClickEvent, window, cx| {
                                                    this.image_modal = None;
                                                    this.activate_block(edit_ix, window, cx);
                                                },
                                            ))
                                            .child("编辑源码"),
                                    ),
                            ),
                    ),
            )
    }

    fn help_modal_overlay(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme();
        let rows = [
            ("Alt + F / E / P / O / V / H", "快速展开一级菜单：文件 / 编辑 / 段落 / 格式 / 视图 / 帮助"),
            ("Ctrl + N / Shift+N", "新建空白文稿 / 新建独立桌面窗口"),
            ("Ctrl + O / Shift+O", "打开本地文件 / 打开工作区文件夹（左侧文件树）"),
            ("Ctrl + S / Shift+S", "原子保存（.tmp → sync_all → rename）/ 另存为"),
            ("Ctrl + P", "生成 A4 印刷级预览（离线 4x Typst 公式）并打印 / 另存 PDF"),
            ("Ctrl + /  或  Ctrl+Shift+D", "切换纯源码模式 / 左右分栏实时对照模式"),
            ("Ctrl + B / I / K / M", "行内加粗 / 斜体 / 插入超链接 / 行内数学公式"),
            ("Ctrl + V / 拖放图片", "直接粘贴系统截图、图片文件或 Data URI（自动落盘渲染）"),
            ("Ctrl + 1~4 / Ctrl + 0", "快速切换一级~四级标题与正文段落"),
            ("Ctrl + F / Ctrl + H", "打开全文搜索 / 查找并替换（全部支持撤销）"),
            ("单击段落 / Esc / Ctrl+Enter", "切源码卡片 / 写回渲染 / 下方无缝插块"),
            ("双击公式 / 点 🔍 2x", "打开 2x Retina 高分屏 BGRA 放大灯箱"),
            ("Ctrl + Shift + E / L / B", "专注模式 / 明暗双主题 / 显隐快捷工具栏"),
        ];

        let mut body = div().p(px(16.0)).flex().flex_col().gap(px(7.0));
        for (k, v) in rows {
            body = body.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(12.0))
                    .child(
                        div()
                            .px(px(7.0))
                            .py(px(2.0))
                            .rounded(px(4.0))
                            .bg(rgb(t.bg_code_inline))
                            .text_size(px(11.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(t.accent_bar))
                            .child(k),
                    )
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(rgb(t.text_secondary))
                            .child(v),
                    ),
            );
        }

        div()
            .id("help-modal-backdrop")
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .bg(rgba(t.backdrop_rgba))
            .flex()
            .items_center()
            .justify_center()
            .p(px(24.0))
            .on_click(cx.listener(|this, _ev: &ClickEvent, window, cx| {
                this.help_open = false;
                this.focus_handle.focus(window, cx);
                cx.notify();
            }))
            .child(
                div()
                    .id("help-modal-card")
                    .w(px(540.0))
                    .max_w_full()
                    .rounded(px(12.0))
                    .border_1()
                    .border_color(rgb(t.border_subtle))
                    .bg(rgb(t.bg_elevated))
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .on_click(cx.listener(|_this, _ev: &ClickEvent, _window, cx| {
                        cx.stop_propagation();
                    }))
                    .child(
                        div()
                            .h(px(40.0))
                            .px(px(16.0))
                            .bg(rgb(t.bg_frame))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(px(13.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(t.text_primary))
                                    .child("Velo-MD 快捷键与交互指南 (F1)"),
                            )
                            .child(
                                div()
                                    .id("help-close-btn")
                                    .w(px(24.0))
                                    .h(px(24.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded(px(5.0))
                                    .text_size(px(13.0))
                                    .text_color(rgb(t.text_secondary))
                                    .cursor_pointer()
                                    .hover(move |s| s.bg(rgb(t.bg_hover)))
                                    .on_click(cx.listener(
                                        |this, _ev: &ClickEvent, window, cx| {
                                            this.help_open = false;
                                            this.focus_handle.focus(window, cx);
                                            cx.notify();
                                        },
                                    ))
                                    .child("✕"),
                            ),
                    )
                    .child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)))
                    .child(body),
            )
    }

    // ---------------------------------------------------------------- 安全软件更新（启动自动检测 + 防劫持通道 + 关于弹窗更新中心）

    fn trigger_update_check(&mut self, manual: bool, cx: &mut Context<Self>) {
        if matches!(self.update_state, UpdateUiState::Downloading { .. }) {
            if manual {
                self.show_toast("正在下载已校验更新包，请等待完成或先取消", false);
                cx.notify();
            }
            return;
        }
        self.update_check_gen = self.update_check_gen.wrapping_add(1);
        let check_gen = self.update_check_gen;
        let mode = self.settings.update_channel;
        let mirror_pref = self.settings.update_mirror;

        if manual {
            self.update_state = UpdateUiState::Checking;
            cx.notify();
        }

        let executor = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            if !manual {
                // 启动静默检测延迟 5s，避免用户在刚启动打开首个文件/文件夹时争抢 Windows DLL 加载锁与后台线程池。
                executor.timer(Duration::from_millis(5000)).await;
                let still_valid = this
                    .update(cx, |this, _cx| {
                        if this.update_check_gen != check_gen
                            || matches!(this.update_state, UpdateUiState::Downloading { .. })
                        {
                            return false;
                        }
                        if matches!(
                            this.update_state,
                            UpdateUiState::Idle | UpdateUiState::Error { .. }
                        ) {
                            this.update_state = UpdateUiState::Checking;
                        }
                        true
                    })
                    .unwrap_or(false);
                if !still_valid {
                    return;
                }
            }
            let res = executor
                .spawn(async move { updater::check_for_updates(mode, mirror_pref) })
                .await;

            this.update(cx, |this, cx| {
                if this.update_check_gen != check_gen {
                    return;
                }
                if matches!(this.update_state, UpdateUiState::Downloading { .. }) {
                    return;
                }
                match res {
                    Ok(UpdateCheckOutcome::UpToDate {
                        channel_label,
                        elapsed_ms,
                        switched_to_mirror,
                        ..
                    }) => {
                        this.update_state = UpdateUiState::UpToDate {
                            channel: channel_label,
                            elapsed_ms,
                            switched_mirror: switched_to_mirror,
                        };
                        this.update_banner_visible = false;
                    }
                    Ok(UpdateCheckOutcome::Available(info)) => {
                        let skipped = !manual
                            && !this.settings.skipped_update_version.is_empty()
                            && this.settings.skipped_update_version == info.version;
                        if !skipped && (!this.update_banner_dismissed || manual) {
                            this.update_banner_visible = !this.about_open;
                        }
                        this.update_state = UpdateUiState::Available(info);
                    }
                    Err(err) => {
                        if manual {
                            this.update_state = UpdateUiState::Error {
                                message: err.message,
                                is_security_alert: err.is_security_alert,
                            };
                        } else if err.is_security_alert {
                            this.update_state = UpdateUiState::Error {
                                message: err.message,
                                is_security_alert: true,
                            };
                            this.update_banner_visible = true;
                        } else {
                            // 启动离线或网络波动时保持静默，不弹窗打扰写作。
                            this.update_state = UpdateUiState::Idle;
                        }
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn start_update_download(&mut self, cx: &mut Context<Self>) {
        let info = match &self.update_state {
            UpdateUiState::Available(info) => info.clone(),
            UpdateUiState::ReadyToInstall { info, .. } => info.clone(),
            _ => return,
        };
        let mode = self.settings.update_channel;
        let mirror_pref = self.settings.update_mirror;
        let initial_channel = match mode {
            UpdateChannelMode::GithubDirect => "GitHub 官方直连",
            UpdateChannelMode::ChinaMirror => "中国大陆镜像加速",
            UpdateChannelMode::Auto => {
                if info.switched_to_mirror {
                    "中国大陆镜像加速（已自动切换）"
                } else {
                    "GitHub 官方直连（过慢自动切镜像）"
                }
            }
        };
        let total_hint = info.exact_size.unwrap_or(info.display_size);
        let progress = Arc::new(DownloadProgress::new(total_hint, initial_channel));
        self.update_state = UpdateUiState::Downloading {
            info: info.clone(),
            progress: progress.clone(),
        };
        self.update_banner_visible = false;
        cx.notify();

        let executor = cx.background_executor().clone();
        let poll_executor = executor.clone();
        let info_bg = info.clone();
        let progress_bg = progress.clone();

        cx.spawn(async move |this, cx| {
            let res = executor
                .spawn(async move {
                    updater::download_and_verify_update(&info_bg, mode, mirror_pref, progress_bg)
                })
                .await;

            this.update(cx, |this, cx| {
                match res {
                    Ok(done) => {
                        this.update_state = UpdateUiState::ReadyToInstall {
                            info: info.clone(),
                            saved_path: done.saved_path,
                            sha256_hex: done.sha256_hex,
                            channel: done.channel_label,
                            switched_mirror: done.switched_to_mirror,
                            can_self_replace: done.can_windows_self_replace,
                        };
                        this.show_toast("✓ 更新包已通过防劫持 SHA-256 严格校验", false);
                    }
                    Err(err) => {
                        if err.message.contains("已取消") {
                            this.update_state = UpdateUiState::Available(info.clone());
                            this.show_toast("已取消更新下载", false);
                        } else {
                            this.update_state = UpdateUiState::Error {
                                message: err.message,
                                is_security_alert: err.is_security_alert,
                            };
                        }
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();

        // 轻量 150ms 进度刷新循环：下载结束或取消后自动退出。
        cx.spawn(async move |this, cx| {
            loop {
                poll_executor.timer(Duration::from_millis(150)).await;
                let keep = this
                    .update(cx, |this, cx| {
                        let active = matches!(this.update_state, UpdateUiState::Downloading { .. });
                        if active {
                            cx.notify();
                        }
                        active
                    })
                    .unwrap_or(false);
                if !keep {
                    break;
                }
            }
        })
        .detach();
    }

    fn cancel_update_download(&mut self, cx: &mut Context<Self>) {
        if let UpdateUiState::Downloading { progress, .. } = &self.update_state {
            progress.cancel_requested.store(true, Ordering::Relaxed);
            cx.notify();
        }
    }

    fn apply_downloaded_update(&mut self, cx: &mut Context<Self>) {
        let (saved_path, sha256_hex, can_self_replace) = match &self.update_state {
            UpdateUiState::ReadyToInstall {
                saved_path,
                sha256_hex,
                can_self_replace,
                ..
            } => (saved_path.clone(), sha256_hex.clone(), *can_self_replace),
            _ => return,
        };

        if can_self_replace {
            if self.has_unsaved_changes(cx) {
                self.show_toast("⚠ 当前文稿有未保存修改，请先按 Ctrl+S 保存后再重启更新", true);
                cx.notify();
                return;
            }
            match updater::apply_windows_self_update_and_spawn(&saved_path, &sha256_hex) {
                Ok(()) => {
                    self.allow_close_without_prompt = true;
                    cx.quit();
                }
                Err(err) => {
                    self.show_toast(err, true);
                    let _ = updater::reveal_downloaded_package(&saved_path);
                    cx.notify();
                }
            }
        } else {
            match updater::reveal_downloaded_package(&saved_path) {
                Ok(()) => self.show_toast("✓ 已打开已校验安装包所在目录", false),
                Err(err) => self.show_toast(format!("打开目录失败: {err}"), true),
            }
            cx.notify();
        }
    }

    /// 启动自动检测发现新版本（或触发安全劫持告警）时的顶部非阻塞提示条（欢迎页与编辑页共用）。
    fn update_prompt_banner(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.update_banner_visible {
            return None;
        }
        let t = self.theme();
        match &self.update_state {
            UpdateUiState::Available(info) => {
                let ver_text = format!("发现新版本 v{}", info.version);
                let detail_text = if info.switched_to_mirror {
                    format!(
                        "{} · GitHub 较慢已自动切换大陆镜像",
                        info.trust_proof.badge_text()
                    )
                } else {
                    format!(
                        "{} · 通道：{}",
                        info.trust_proof.badge_text(),
                        info.detected_channel
                    )
                };
                let skip_ver = info.version.clone();
                Some(
                    div()
                        .id("update-prompt-banner")
                        .min_h(px(36.0))
                        .w_full()
                        .px(px(14.0))
                        .py(px(5.0))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .bg(rgb(t.emerald_soft_bg))
                        .child(
                            div()
                                .px(px(7.0))
                                .py(px(2.0))
                                .rounded(px(999.0))
                                .bg(rgb(t.emerald))
                                .text_size(px(10.5))
                                .font_weight(FontWeight::BOLD)
                                .text_color(rgb(0xFFFF_FFFF))
                                .child(ver_text),
                        )
                        .child(
                            div()
                                .text_size(px(11.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(t.text_primary))
                                .child(format!("🛡 {detail_text}")),
                        )
                        .child(div().flex_1())
                        .child(
                            div()
                                .id("update-banner-now")
                                .h(px(24.0))
                                .px(px(10.0))
                                .flex()
                                .items_center()
                                .rounded(px(5.0))
                                .bg(rgb(t.accent))
                                .text_size(px(11.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(0xFFFF_FFFF))
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                                    this.open_menu = None;
                                    this.help_open = false;
                                    this.settings_open = false;
                                    this.about_open = true;
                                    this.update_banner_visible = false;
                                    this.start_update_download(cx);
                                }))
                                .child("立即安全更新"),
                        )
                        .child(
                            div()
                                .id("update-banner-detail")
                                .h(px(24.0))
                                .px(px(9.0))
                                .flex()
                                .items_center()
                                .rounded(px(5.0))
                                .border_1()
                                .border_color(rgb(t.border_subtle))
                                .bg(rgb(t.bg_elevated))
                                .text_size(px(11.0))
                                .text_color(rgb(t.text_primary))
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                                    this.open_menu = None;
                                    this.help_open = false;
                                    this.settings_open = false;
                                    this.about_open = true;
                                    this.update_banner_visible = false;
                                    cx.notify();
                                }))
                                .child("查看详情"),
                        )
                        .child(
                            div()
                                .id("update-banner-skip")
                                .h(px(24.0))
                                .px(px(8.0))
                                .flex()
                                .items_center()
                                .rounded(px(5.0))
                                .text_size(px(11.0))
                                .text_color(rgb(t.text_secondary))
                                .cursor_pointer()
                                .hover(move |s| s.bg(rgb(t.bg_hover)))
                                .on_click(cx.listener(move |this, _ev: &ClickEvent, _window, cx| {
                                    this.settings.skipped_update_version = skip_ver.clone();
                                    let _ = this.settings.save();
                                    this.update_banner_visible = false;
                                    this.update_banner_dismissed = true;
                                    this.show_toast(
                                        format!("已忽略 v{} 的启动提醒（仍可在「关于」手动更新）", skip_ver),
                                        false,
                                    );
                                    cx.notify();
                                }))
                                .child("忽略此版"),
                        )
                        .child(
                            div()
                                .id("update-banner-close")
                                .w(px(22.0))
                                .h(px(22.0))
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded(px(4.0))
                                .cursor_pointer()
                                .hover(move |s| s.bg(rgb(t.bg_hover)))
                                .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                                    this.update_banner_visible = false;
                                    this.update_banner_dismissed = true;
                                    cx.notify();
                                }))
                                .child(
                                    Icon::new(IconName::Close)
                                        .small()
                                        .text_color(rgb(t.text_secondary)),
                                ),
                        )
                        .into_any_element(),
                )
            }
            UpdateUiState::Error {
                message,
                is_security_alert: true,
            } => Some(
                div()
                    .id("update-security-banner")
                    .min_h(px(36.0))
                    .w_full()
                    .px(px(14.0))
                    .py(px(5.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .bg(rgb(t.danger_bg))
                    .child(
                        div()
                            .text_size(px(11.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(t.danger))
                            .child(format!("⛔ 更新通道安全拦截：{message}")),
                    )
                    .child(div().flex_1())
                    .child(
                        div()
                            .id("update-sec-detail")
                            .h(px(24.0))
                            .px(px(9.0))
                            .flex()
                            .items_center()
                            .rounded(px(5.0))
                            .border_1()
                            .border_color(rgb(t.danger))
                            .text_size(px(11.0))
                            .text_color(rgb(t.danger))
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                                this.about_open = true;
                                this.update_banner_visible = false;
                                cx.notify();
                            }))
                            .child("打开关于处理"),
                    )
                    .child(
                        div()
                            .id("update-sec-close")
                            .w(px(22.0))
                            .h(px(22.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(4.0))
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                                this.update_banner_visible = false;
                                cx.notify();
                            }))
                            .child(Icon::new(IconName::Close).small().text_color(rgb(t.danger))),
                    )
                    .into_any_element(),
            ),
            _ => None,
        }
    }

    fn about_modal_overlay(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme();
        let auto_check = self.settings.auto_check_updates;
        let active_channel = self.settings.update_channel;
        let active_mirror = self.settings.update_mirror;
        let show_mirror_picker = matches!(
            active_channel,
            UpdateChannelMode::Auto | UpdateChannelMode::ChinaMirror
        );

        let channel_btn = |id_str: &'static str,
                           mode: UpdateChannelMode,
                           label: &'static str,
                           cx: &mut Context<Self>| {
            let selected = active_channel == mode;
            div()
                .id(id_str)
                .flex_1()
                .h(px(28.0))
                .px(px(8.0))
                .rounded(px(6.0))
                .border_1()
                .border_color(rgb(if selected {
                    t.accent
                } else {
                    t.border_hairline
                }))
                .bg(rgb(if selected {
                    t.accent_soft_bg
                } else {
                    t.bg_elevated
                }))
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(11.0))
                .font_weight(if selected {
                    FontWeight::SEMIBOLD
                } else {
                    FontWeight::NORMAL
                })
                .text_color(rgb(if selected {
                    t.accent_bar
                } else {
                    t.text_secondary
                }))
                .cursor_pointer()
                .hover(move |s| s.bg(rgb(t.bg_hover)))
                .on_click(cx.listener(move |this, _ev: &ClickEvent, _window, cx| {
                    this.settings.update_channel = mode;
                    let _ = this.settings.save();
                    cx.notify();
                }))
                .child(label)
        };

        let mirror_btn = |id_str: &'static str,
                          mid: ChinaMirrorId,
                          label: &'static str,
                          cx: &mut Context<Self>| {
            let selected = active_mirror == mid;
            div()
                .id(id_str)
                .h(px(24.0))
                .px(px(8.0))
                .rounded(px(5.0))
                .border_1()
                .border_color(rgb(if selected {
                    t.emerald
                } else {
                    t.border_hairline
                }))
                .bg(rgb(if selected {
                    t.emerald_soft_bg
                } else {
                    t.bg_elevated
                }))
                .flex()
                .items_center()
                .text_size(px(10.5))
                .font_weight(if selected {
                    FontWeight::SEMIBOLD
                } else {
                    FontWeight::NORMAL
                })
                .text_color(rgb(if selected {
                    t.emerald
                } else {
                    t.text_secondary
                }))
                .cursor_pointer()
                .hover(move |s| s.bg(rgb(t.bg_hover)))
                .on_click(cx.listener(move |this, _ev: &ClickEvent, _window, cx| {
                    this.settings.update_mirror = mid;
                    let _ = this.settings.save();
                    cx.notify();
                }))
                .child(label)
        };

        let status_panel: AnyElement = match &self.update_state {
            UpdateUiState::Idle => div()
                .w_full()
                .p(px(10.0))
                .rounded(px(7.0))
                .bg(rgb(t.bg_elevated))
                .border_1()
                .border_color(rgb(t.border_hairline))
                .flex()
                .flex_col()
                .gap(px(8.0))
                .child(
                    div()
                        .text_size(px(11.0))
                        .text_color(rgb(t.text_secondary))
                        .child("🛡 防劫持严格校验已就绪：限定 HTTPS 预设白名单 · 官方源 / 双独立源 SHA-256 交叉核验 · 二进制文件头校验"),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            div()
                                .id("about-check-update-idle")
                                .h(px(28.0))
                                .px(px(14.0))
                                .rounded(px(6.0))
                                .bg(rgb(t.accent))
                                .flex()
                                .items_center()
                                .gap(px(5.0))
                                .text_size(px(11.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(0xFFFF_FFFF))
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                                    this.trigger_update_check(true, cx);
                                }))
                                .child(
                                    Icon::new(IconName::RotateCw)
                                        .small()
                                        .text_color(rgb(0xFFFF_FFFF)),
                                )
                                .child("立即检查更新"),
                        )
                        .child(
                            div()
                                .id("about-open-releases-idle")
                                .h(px(28.0))
                                .px(px(10.0))
                                .rounded(px(6.0))
                                .border_1()
                                .border_color(rgb(t.border_subtle))
                                .bg(rgb(t.bg_canvas))
                                .flex()
                                .items_center()
                                .gap(px(4.0))
                                .text_size(px(11.0))
                                .text_color(rgb(t.text_secondary))
                                .cursor_pointer()
                                .hover(move |s| s.bg(rgb(t.bg_hover)))
                                .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                                    if let Err(err) = updater::open_official_release_page(None) {
                                        this.show_toast(format!("打开浏览器失败: {err}"), true);
                                        cx.notify();
                                    }
                                }))
                                .child(
                                    Icon::new(IconName::ExternalLink)
                                        .small()
                                        .text_color(rgb(t.text_secondary)),
                                )
                                .child("官方发布页"),
                        ),
                )
                .into_any_element(),

            UpdateUiState::Checking => {
                let checking_msg = match active_channel {
                    UpdateChannelMode::Auto => {
                        "⏳ 正在探测 GitHub 官方通道（超过 2.5s 将自动切换中国大陆镜像并交叉核验 SHA-256）…"
                    }
                    UpdateChannelMode::GithubDirect => {
                        "⏳ 正在通过 GitHub 官方 TLS 通道检测最新版本…"
                    }
                    UpdateChannelMode::ChinaMirror => {
                        "⏳ 正在通过中国大陆加速镜像检测更新并执行防劫持 SHA-256 交叉核验…"
                    }
                };
                div()
                    .w_full()
                    .p(px(10.0))
                    .rounded(px(7.0))
                    .bg(rgb(t.accent_soft_bg))
                    .border_1()
                    .border_color(rgb(t.accent))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        Icon::new(IconName::RotateCw)
                            .small()
                            .text_color(rgb(t.accent_bar)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .text_size(px(11.5))
                            .text_color(rgb(t.text_primary))
                            .child(checking_msg),
                    )
                    .into_any_element()
            }

            UpdateUiState::UpToDate {
                channel,
                elapsed_ms,
                switched_mirror,
            } => {
                let channel_note = if *switched_mirror {
                    format!("通道：{channel}（{elapsed_ms} ms · GitHub 较慢已自动切镜像）")
                } else {
                    format!("通道：{channel}（{elapsed_ms} ms）")
                };
                div()
                    .w_full()
                    .p(px(10.0))
                    .rounded(px(7.0))
                    .bg(rgb(t.emerald_soft_bg))
                    .border_1()
                    .border_color(rgb(t.emerald))
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(6.0))
                                    .child(
                                        Icon::new(IconName::CircleCheck)
                                            .small()
                                            .text_color(rgb(t.emerald)),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(12.0))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(t.emerald))
                                            .child(format!(
                                                "当前已是最新版本 (v{})",
                                                updater::CURRENT_VERSION
                                            )),
                                    ),
                            )
                            .child(
                                div()
                                    .id("about-recheck-uptodate")
                                    .h(px(24.0))
                                    .px(px(9.0))
                                    .rounded(px(5.0))
                                    .border_1()
                                    .border_color(rgb(t.border_subtle))
                                    .bg(rgb(t.bg_elevated))
                                    .flex()
                                    .items_center()
                                    .text_size(px(10.5))
                                    .text_color(rgb(t.text_primary))
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                                        this.trigger_update_check(true, cx);
                                    }))
                                    .child("重新检查"),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(10.5))
                            .text_color(rgb(t.text_secondary))
                            .child(channel_note),
                    )
                    .into_any_element()
            }

            UpdateUiState::Available(info) => {
                let sha_full = info.expected_sha256.clone();
                let sha_short = if sha_full.len() >= 24 {
                    format!("{}…{}", &sha_full[..12], &sha_full[sha_full.len() - 10..])
                } else {
                    sha_full.clone()
                };
                let size_str = if info.display_size > 0 {
                    updater::format_human_bytes(info.display_size)
                } else {
                    "校验时确认".to_owned()
                };
                let tag_open = info.tag.clone();
                let meta_line = if info.published_at.is_empty() {
                    format!("安装包：{} ({size_str})", info.asset_name)
                } else {
                    format!(
                        "安装包：{} ({size_str}) · 发布日期 {}",
                        info.asset_name, info.published_at
                    )
                };
                let channel_line = if info.switched_to_mirror {
                    format!(
                        "🛡 {} · 通道：{}（GitHub 较慢已自动切换）",
                        info.trust_proof.badge_text(),
                        info.detected_channel
                    )
                } else {
                    format!(
                        "🛡 {} · 通道：{} ({} ms)",
                        info.trust_proof.badge_text(),
                        info.detected_channel,
                        info.elapsed_ms
                    )
                };

                let mut box_el = div()
                    .w_full()
                    .p(px(10.0))
                    .rounded(px(7.0))
                    .bg(rgb(t.accent_soft_bg))
                    .border_1()
                    .border_color(rgb(t.accent))
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(rgb(t.text_primary))
                                    .child(format!("发现新版本 Velo-MD {}", info.tag)),
                            )
                            .child(
                                div()
                                    .px(px(6.0))
                                    .py(px(1.5))
                                    .rounded(px(4.0))
                                    .bg(rgb(t.emerald_soft_bg))
                                    .text_size(px(10.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(t.emerald))
                                    .child("SHA-256 已锁定"),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(10.5))
                            .text_color(rgb(t.emerald))
                            .child(channel_line),
                    )
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(rgb(t.text_secondary))
                            .child(meta_line),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .px(px(8.0))
                            .py(px(4.0))
                            .rounded(px(5.0))
                            .bg(rgb(t.bg_canvas))
                            .child(
                                div()
                                    .text_size(px(10.5))
                                    .text_color(rgb(t.text_muted))
                                    .child(format!("SHA-256: {sha_short}")),
                            )
                            .child(
                                div()
                                    .id("about-copy-sha256")
                                    .px(px(6.0))
                                    .py(px(1.0))
                                    .rounded(px(4.0))
                                    .text_size(px(10.0))
                                    .text_color(rgb(t.accent_bar))
                                    .cursor_pointer()
                                    .hover(move |s| s.bg(rgb(t.bg_hover)))
                                    .on_click(cx.listener(move |this, _ev: &ClickEvent, _window, cx| {
                                        cx.write_to_clipboard(ClipboardItem::new_string(
                                            sha_full.clone(),
                                        ));
                                        this.show_toast("✓ 已复制完整 64 位 SHA-256 校验指纹", false);
                                        cx.notify();
                                    }))
                                    .child("复制指纹"),
                            ),
                    );

                if !info.notes_preview.is_empty() {
                    box_el = box_el.child(
                        div()
                            .text_size(px(10.5))
                            .text_color(rgb(t.text_secondary))
                            .child(format!("更新摘要：{}", info.notes_preview)),
                    );
                }

                box_el
                    .child(
                        div()
                            .mt(px(2.0))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .id("about-start-download")
                                    .h(px(28.0))
                                    .px(px(14.0))
                                    .rounded(px(6.0))
                                    .bg(rgb(t.accent))
                                    .flex()
                                    .items_center()
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(0xFFFF_FFFF))
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                                        this.start_update_download(cx);
                                    }))
                                    .child("安全下载并校验更新"),
                            )
                            .child(
                                div()
                                    .id("about-open-tag-release")
                                    .h(px(28.0))
                                    .px(px(10.0))
                                    .rounded(px(6.0))
                                    .border_1()
                                    .border_color(rgb(t.border_subtle))
                                    .bg(rgb(t.bg_elevated))
                                    .flex()
                                    .items_center()
                                    .gap(px(4.0))
                                    .text_size(px(11.0))
                                    .text_color(rgb(t.text_primary))
                                    .cursor_pointer()
                                    .on_click(cx.listener(move |this, _ev: &ClickEvent, _window, cx| {
                                        if let Err(err) =
                                            updater::open_official_release_page(Some(&tag_open))
                                        {
                                            this.show_toast(format!("打开浏览器失败: {err}"), true);
                                            cx.notify();
                                        }
                                    }))
                                    .child(
                                        Icon::new(IconName::ExternalLink)
                                            .small()
                                            .text_color(rgb(t.text_secondary)),
                                    )
                                    .child("官方发布页"),
                            )
                            .child(
                                div()
                                    .id("about-recheck-avail")
                                    .h(px(28.0))
                                    .px(px(8.0))
                                    .rounded(px(6.0))
                                    .flex()
                                    .items_center()
                                    .text_size(px(11.0))
                                    .text_color(rgb(t.text_secondary))
                                    .cursor_pointer()
                                    .hover(move |s| s.bg(rgb(t.bg_hover)))
                                    .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                                        this.trigger_update_check(true, cx);
                                    }))
                                    .child("刷新"),
                            ),
                    )
                    .into_any_element()
            }

            UpdateUiState::Downloading { info, progress } => {
                let done = progress.downloaded_bytes.load(Ordering::Relaxed);
                let total = progress.total_bytes.load(Ordering::Relaxed);
                let speed = progress.speed_bps.load(Ordering::Relaxed);
                let switched = progress.switched_to_mirror.load(Ordering::Relaxed);
                let channel_now = progress.channel();
                let ratio = if total > 0 {
                    (done as f64 / total as f64).clamp(0.0, 1.0) as f32
                } else {
                    0.0
                };
                let pct = (ratio * 100.0).round() as u32;
                let track_w = 436.0f32;
                let fill_w = if total > 0 {
                    (track_w * ratio).max(if done > 0 { 6.0 } else { 0.0 })
                } else if done > 0 {
                    88.0
                } else {
                    18.0
                };
                let stats_text = if total > 0 {
                    format!(
                        "{pct}% · {} / {} · {}/s",
                        updater::format_human_bytes(done),
                        updater::format_human_bytes(total),
                        updater::format_human_bytes(speed)
                    )
                } else {
                    format!(
                        "已下载 {} · {}/s",
                        updater::format_human_bytes(done),
                        updater::format_human_bytes(speed)
                    )
                };
                let channel_desc = if switched {
                    format!("⚡ GitHub 过慢已自动切换：{channel_now}（锁定官方 SHA-256 校验）")
                } else {
                    format!("当前下载通道：{channel_now}（实时监控速率与 SHA-256 流式校验）")
                };

                div()
                    .w_full()
                    .p(px(10.0))
                    .rounded(px(7.0))
                    .bg(rgb(t.accent_soft_bg))
                    .border_1()
                    .border_color(rgb(t.accent))
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(t.text_primary))
                                    .child(format!("正在安全下载 {}", info.asset_name)),
                            )
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(t.accent_bar))
                                    .child(stats_text),
                            ),
                    )
                    .child(
                        div()
                            .w(px(track_w))
                            .max_w_full()
                            .h(px(7.0))
                            .rounded(px(999.0))
                            .bg(rgb(t.bg_canvas))
                            .overflow_hidden()
                            .child(
                                div()
                                    .h_full()
                                    .w(px(fill_w))
                                    .rounded(px(999.0))
                                    .bg(rgb(t.accent)),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .flex_1()
                                    .text_size(px(10.5))
                                    .text_color(rgb(t.text_secondary))
                                    .child(channel_desc),
                            )
                            .child(
                                div()
                                    .id("about-cancel-download")
                                    .h(px(24.0))
                                    .px(px(9.0))
                                    .rounded(px(5.0))
                                    .border_1()
                                    .border_color(rgb(t.border_subtle))
                                    .bg(rgb(t.bg_elevated))
                                    .flex()
                                    .items_center()
                                    .text_size(px(10.5))
                                    .text_color(rgb(t.danger))
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                                        this.cancel_update_download(cx);
                                    }))
                                    .child("取消"),
                            ),
                    )
                    .into_any_element()
            }

            UpdateUiState::ReadyToInstall {
                info,
                saved_path,
                sha256_hex,
                channel,
                switched_mirror,
                can_self_replace,
            } => {
                let sha_short = if sha256_hex.len() >= 24 {
                    format!(
                        "{}…{}",
                        &sha256_hex[..12],
                        &sha256_hex[sha256_hex.len() - 10..]
                    )
                } else {
                    sha256_hex.clone()
                };
                let saved_display = saved_path.display().to_string();
                let path_for_reveal = saved_path.clone();
                let linux_cmd = updater::linux_install_command_hint(saved_path);
                let channel_info = if *switched_mirror {
                    format!("下载通道：{channel}（自动加速）· 二进制头与 SHA-256 全量一致")
                } else {
                    format!("下载通道：{channel} · 二进制头与 SHA-256 全量一致")
                };

                let mut actions = div().mt(px(2.0)).flex().flex_row().items_center().gap(px(8.0));
                if *can_self_replace {
                    actions = actions.child(
                        div()
                            .id("about-apply-self-update")
                            .h(px(28.0))
                            .px(px(14.0))
                            .rounded(px(6.0))
                            .bg(rgb(t.emerald))
                            .flex()
                            .items_center()
                            .text_size(px(11.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(0xFFFF_FFFF))
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                                this.apply_downloaded_update(cx);
                            }))
                            .child("立即替换并重启完成更新"),
                    );
                }
                actions = actions.child(
                    div()
                        .id("about-reveal-package")
                        .h(px(28.0))
                        .px(px(11.0))
                        .rounded(px(6.0))
                        .bg(rgb(if *can_self_replace {
                            t.bg_elevated
                        } else {
                            t.emerald
                        }))
                        .border_1()
                        .border_color(rgb(if *can_self_replace {
                            t.border_subtle
                        } else {
                            t.emerald
                        }))
                        .flex()
                        .items_center()
                        .gap(px(4.0))
                        .text_size(px(11.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(if *can_self_replace {
                            t.text_primary
                        } else {
                            0xFFFF_FFFF
                        }))
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _ev: &ClickEvent, _window, cx| {
                            match updater::reveal_downloaded_package(&path_for_reveal) {
                                Ok(()) => this.show_toast("✓ 已定位已校验安装包", false),
                                Err(err) => this.show_toast(format!("打开目录失败: {err}"), true),
                            }
                            cx.notify();
                        }))
                        .child(
                            Icon::new(IconName::FolderOpen)
                                .small()
                                .text_color(rgb(if *can_self_replace {
                                    t.text_secondary
                                } else {
                                    0xFFFF_FFFF
                                })),
                        )
                        .child("打开安装包目录"),
                );

                #[cfg(target_os = "linux")]
                {
                    actions = actions.child(
                        div()
                            .id("about-copy-linux-cmd")
                            .h(px(28.0))
                            .px(px(10.0))
                            .rounded(px(6.0))
                            .border_1()
                            .border_color(rgb(t.border_subtle))
                            .bg(rgb(t.bg_elevated))
                            .flex()
                            .items_center()
                            .gap(px(4.0))
                            .text_size(px(11.0))
                            .text_color(rgb(t.text_primary))
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _ev: &ClickEvent, _window, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(linux_cmd.clone()));
                                this.show_toast("✓ 已复制终端安装命令", false);
                                cx.notify();
                            }))
                            .child(Icon::new(IconName::Copy).small().text_color(rgb(t.text_secondary)))
                            .child("复制安装命令"),
                    );
                }
                #[cfg(not(target_os = "linux"))]
                let _ = linux_cmd;

                div()
                    .w_full()
                    .p(px(10.0))
                    .rounded(px(7.0))
                    .bg(rgb(t.emerald_soft_bg))
                    .border_1()
                    .border_color(rgb(t.emerald))
                    .flex()
                    .flex_col()
                    .gap(px(5.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .child(
                                Icon::new(IconName::CircleCheck)
                                    .small()
                                    .text_color(rgb(t.emerald)),
                            )
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(rgb(t.emerald))
                                    .child(format!(
                                        "Velo-MD {} 下载完成并通过严格 SHA-256 校验！",
                                        info.tag
                                    )),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(10.5))
                            .text_color(rgb(t.text_secondary))
                            .child(channel_info),
                    )
                    .child(
                        div()
                            .text_size(px(10.5))
                            .text_color(rgb(t.text_secondary))
                            .child(format!("核验指纹：{sha_short} (100% 匹配)")),
                    )
                    .child(
                        div()
                            .text_size(px(10.5))
                            .text_color(rgb(t.text_muted))
                            .child(format!("保存路径：{}", truncate(&saved_display, 58))),
                    )
                    .child(actions)
                    .into_any_element()
            }

            UpdateUiState::Error {
                message,
                is_security_alert,
            } => {
                let bg_c = if *is_security_alert {
                    t.danger_bg
                } else {
                    t.amber_soft_bg
                };
                let accent_c = if *is_security_alert {
                    t.danger
                } else {
                    t.amber
                };
                let title_str = if *is_security_alert {
                    "⛔ 防劫持安全校验拦截"
                } else {
                    "⚠ 检查或下载更新未完成"
                };
                div()
                    .w_full()
                    .p(px(10.0))
                    .rounded(px(7.0))
                    .bg(rgb(bg_c))
                    .border_1()
                    .border_color(rgb(accent_c))
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .child(
                                Icon::new(IconName::CircleAlert)
                                    .small()
                                    .text_color(rgb(accent_c)),
                            )
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(rgb(accent_c))
                                    .child(title_str),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(rgb(t.text_primary))
                            .child(message.clone()),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .id("about-retry-update")
                                    .h(px(26.0))
                                    .px(px(12.0))
                                    .rounded(px(5.0))
                                    .bg(rgb(t.accent))
                                    .flex()
                                    .items_center()
                                    .text_size(px(11.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(0xFFFF_FFFF))
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                                        this.trigger_update_check(true, cx);
                                    }))
                                    .child("重新检测"),
                            )
                            .child(
                                div()
                                    .id("about-switch-github-retry")
                                    .h(px(26.0))
                                    .px(px(10.0))
                                    .rounded(px(5.0))
                                    .border_1()
                                    .border_color(rgb(t.border_subtle))
                                    .bg(rgb(t.bg_elevated))
                                    .flex()
                                    .items_center()
                                    .text_size(px(11.0))
                                    .text_color(rgb(t.text_primary))
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                                        this.settings.update_channel =
                                            UpdateChannelMode::GithubDirect;
                                        let _ = this.settings.save();
                                        this.trigger_update_check(true, cx);
                                    }))
                                    .child("改用 GitHub 官方直连重试"),
                            )
                            .child(
                                div()
                                    .id("about-open-rel-err")
                                    .h(px(26.0))
                                    .px(px(9.0))
                                    .rounded(px(5.0))
                                    .flex()
                                    .items_center()
                                    .text_size(px(11.0))
                                    .text_color(rgb(t.text_secondary))
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                                        if let Err(err) = updater::open_official_release_page(None) {
                                            this.show_toast(format!("打开浏览器失败: {err}"), true);
                                            cx.notify();
                                        }
                                    }))
                                    .child("官方发布页"),
                            ),
                    )
                    .into_any_element()
            }
        };

        let mut update_card = div()
            .mt(px(4.0))
            .w_full()
            .p(px(12.0))
            .rounded(px(8.0))
            .bg(rgb(t.bg_canvas))
            .border_1()
            .border_color(rgb(t.border_hairline))
            .flex()
            .flex_col()
            .gap(px(9.0))
            // 标题行 + 启动自动检测开关
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(rgb(t.text_primary))
                                    .child("软件更新与通道安全校验"),
                            )
                            .child(
                                div()
                                    .px(px(6.0))
                                    .py(px(1.0))
                                    .rounded(px(4.0))
                                    .bg(rgb(t.emerald_soft_bg))
                                    .text_size(px(9.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(t.emerald))
                                    .child("防劫持校验"),
                            ),
                    )
                    .child(
                        div()
                            .id("about-auto-check-toggle")
                            .h(px(24.0))
                            .px(px(9.0))
                            .rounded(px(999.0))
                            .border_1()
                            .border_color(rgb(if auto_check {
                                t.emerald
                            } else {
                                t.border_subtle
                            }))
                            .bg(rgb(if auto_check {
                                t.emerald_soft_bg
                            } else {
                                t.bg_elevated
                            }))
                            .flex()
                            .items_center()
                            .gap(px(4.0))
                            .text_size(px(10.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(if auto_check {
                                t.emerald
                            } else {
                                t.text_muted
                            }))
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                                this.settings.auto_check_updates =
                                    !this.settings.auto_check_updates;
                                let _ = this.settings.save();
                                cx.notify();
                            }))
                            .child(if auto_check {
                                "● 启动自动检测：开"
                            } else {
                                "○ 启动自动检测：关"
                            }),
                    ),
            )
            // 更新通道选择（预设 GitHub 官方 / 中国大陆镜像 / 智能自动切镜像）
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(5.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(t.text_secondary))
                                    .child("更新通道（预设白名单）"),
                            )
                            .child(
                                div()
                                    .text_size(px(10.0))
                                    .text_color(rgb(t.text_muted))
                                    .child(match active_channel {
                                        UpdateChannelMode::Auto => {
                                            "优先 GitHub，过慢（>2.5s 或 <128KB/s）自动切大陆镜像"
                                        }
                                        UpdateChannelMode::GithubDirect => {
                                            "仅直连 GitHub 官方 HTTPS 通道"
                                        }
                                        UpdateChannelMode::ChinaMirror => {
                                            "直走大陆加速镜像 + 强制官方/双源 SHA-256 核验"
                                        }
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .gap(px(6.0))
                            .child(channel_btn(
                                "about-chan-auto",
                                UpdateChannelMode::Auto,
                                "⚡ 智能自动 (推荐)",
                                cx,
                            ))
                            .child(channel_btn(
                                "about-chan-github",
                                UpdateChannelMode::GithubDirect,
                                "GitHub 官方",
                                cx,
                            ))
                            .child(channel_btn(
                                "about-chan-cn",
                                UpdateChannelMode::ChinaMirror,
                                "中国大陆镜像加速",
                                cx,
                            )),
                    ),
            );

        if show_mirror_picker {
            update_card = update_card.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .child(
                        div()
                            .text_size(px(10.5))
                            .text_color(rgb(t.text_muted))
                            .child("中国大陆镜像节点预设（仅允许官方仓库 + 硬编码 HTTPS 节点）："),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .flex_wrap()
                            .gap(px(5.0))
                            .child(mirror_btn(
                                "about-mirror-auto",
                                ChinaMirrorId::AutoFastest,
                                "自动优选",
                                cx,
                            ))
                            .child(mirror_btn(
                                "about-mirror-edgeone",
                                ChinaMirrorId::EdgeOne,
                                "EdgeOne 专线",
                                cx,
                            ))
                            .child(mirror_btn(
                                "about-mirror-ghfast",
                                ChinaMirrorId::GhFast,
                                "GHFast 独立源",
                                cx,
                            ))
                            .child(mirror_btn(
                                "about-mirror-ghproxy",
                                ChinaMirrorId::GhProxy,
                                "GH-Proxy 主干",
                                cx,
                            )),
                    ),
            );
        }

        update_card = update_card.child(status_panel);

        div()
            .id("about-modal-backdrop")
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .bg(rgba(t.backdrop_rgba))
            .flex()
            .items_center()
            .justify_center()
            .p(px(20.0))
            .on_click(cx.listener(|this, _ev: &ClickEvent, window, cx| {
                this.about_open = false;
                this.focus_handle.focus(window, cx);
                cx.notify();
            }))
            .child(
                div()
                    .id("about-modal-card")
                    .w(px(520.0))
                    .max_w_full()
                    .max_h(px(680.0))
                    .rounded(px(12.0))
                    .border_1()
                    .border_color(rgb(t.border_subtle))
                    .bg(rgb(t.bg_elevated))
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .on_click(cx.listener(|_this, _ev: &ClickEvent, _window, cx| {
                        cx.stop_propagation();
                    }))
                    // 顶部品牌抬头
                    .child(
                        div()
                            .px(px(20.0))
                            .pt(px(16.0))
                            .pb(px(12.0))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(12.0))
                            .child(
                                img(self.app_icon.clone())
                                    .w(px(48.0))
                                    .h(px(48.0))
                                    .rounded(px(11.0)),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .flex()
                                    .flex_col()
                                    .gap(px(2.0))
                                    .child(
                                        div()
                                            .text_size(px(17.5))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(rgb(t.text_primary))
                                            .child(concat!("Velo-MD v", env!("CARGO_PKG_VERSION"))),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.5))
                                            .text_color(rgb(t.text_secondary))
                                            .child("高性能桌面Markdown编辑器"),
                                    ),
                            )
                            .child(
                                div()
                                    .id("about-top-close")
                                    .w(px(26.0))
                                    .h(px(26.0))
                                    .rounded(px(6.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .cursor_pointer()
                                    .hover(move |s| s.bg(rgb(t.bg_hover)))
                                    .on_click(cx.listener(|this, _ev: &ClickEvent, window, cx| {
                                        this.about_open = false;
                                        this.focus_handle.focus(window, cx);
                                        cx.notify();
                                    }))
                                    .child(
                                        Icon::new(IconName::Close)
                                            .small()
                                            .text_color(rgb(t.text_secondary)),
                                    ),
                            ),
                    )
                    .child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)))
                    // 可滚动主体（规格卡片 + 软件更新与安全校验中心）
                    .child(
                        div()
                            .id("about-modal-scroll")
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scroll()
                            .px(px(20.0))
                            .py(px(14.0))
                            .flex()
                            .flex_col()
                            .gap(px(10.0))
                            .child(
                                div()
                                    .w_full()
                                    .p(px(11.0))
                                    .rounded(px(8.0))
                                    .bg(rgb(t.bg_canvas))
                                    .border_1()
                                    .border_color(rgb(t.border_hairline))
                                    .flex()
                                    .flex_col()
                                    .gap(px(4.5))
                                    .child(spec_kv(
                                        "UI 引擎",
                                        "Rust + GPUI (DX11 / Metal / Vulkan)".to_owned(),
                                        t.text_primary,
                                        t,
                                    ))
                                    .child(spec_kv(
                                        "文本底座",
                                        "memmap2 + Ropey + 4096B SIMD".to_owned(),
                                        t.emerald,
                                        t,
                                    ))
                                    .child(spec_kv(
                                        "公式管线",
                                        "MiTeX + Typst 0.13 + BGRA8 2x".to_owned(),
                                        t.accent_bar,
                                        t,
                                    ))
                                    .child(spec_kv(
                                        "平台支持",
                                        "Win10+ · macOS 12.3+ · Linux x64/ARM64".to_owned(),
                                        t.text_secondary,
                                        t,
                                    ))
                                    .child(spec_kv(
                                        "开源协议",
                                        "Apache-2.0".to_owned(),
                                        t.text_secondary,
                                        t,
                                    )),
                            )
                            .child(update_card),
                    )
                    .child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)))
                    // 底部操作栏
                    .child(
                        div()
                            .px(px(20.0))
                            .py(px(10.0))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(px(10.5))
                                    .text_color(rgb(t.text_muted))
                                    .child("官方仓库：github.com/yijinglab/velo-md"),
                            )
                            .child(
                                div()
                                    .id("about-close-btn")
                                    .h(px(28.0))
                                    .px(px(18.0))
                                    .rounded(px(6.0))
                                    .bg(rgb(t.accent))
                                    .flex()
                                    .items_center()
                                    .text_size(px(12.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(0xFFFF_FFFF))
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _ev: &ClickEvent, window, cx| {
                                        this.about_open = false;
                                        this.focus_handle.focus(window, cx);
                                        cx.notify();
                                    }))
                                    .child("确定"),
                            ),
                    ),
            )
    }

    // ---------------------------------------------------------------- 设置弹窗（双栏工作台：外观与排版 / 存储与缓存 / 云端图床）

    fn set_dark_mode(&mut self, dark: bool, cx: &mut Context<Self>) {
        if self.dark != dark || self.settings.dark_mode != dark {
            self.dark = dark;
            self.settings.dark_mode = dark;
            KitTheme::change(
                if dark {
                    ThemeMode::Dark
                } else {
                    ThemeMode::Light
                },
                None,
                cx,
            );
            let _ = self.settings.save();
        }
        cx.notify();
    }

    fn refresh_settings_cache_stats(&mut self) {
        self.settings_cache_stats = image_engine::remote_disk_cache_stats();
    }

    fn open_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_menu = None;
        self.help_open = false;
        self.about_open = false;
        self.formula_modal = None;
        self.image_modal = None;
        self.settings_open = true;
        self.settings_test_status = None;
        self.settings_test_url = None;
        self.settings_bed_tab = match self.settings.image_bed_provider {
            ImageBedProvider::TencentCos => 1,
            ImageBedProvider::AliyunOss => 2,
            ImageBedProvider::CustomWeb => 3,
            _ => self.settings_bed_tab.min(3),
        };
        self.refresh_settings_cache_stats();
        sync_inputs_from_settings(&self.settings_inputs, &self.settings, window, cx);
        cx.notify();
    }

    fn close_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sync_settings_inputs_in_render(window, cx);
        self.settings.sanitize();
        let _ = self.settings.save();
        self.settings_open = false;
        self.rebuild_all_heights();
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    fn save_settings_with_toast(&mut self, show_ok: bool, cx: &mut Context<Self>) {
        self.settings.sanitize();
        match self.settings.save() {
            Ok(()) => {
                if show_ok {
                    self.show_toast("✓ 设置已保存并生效", false);
                }
            }
            Err(err) => {
                self.show_toast(format!("保存设置失败: {err}"), true);
            }
        }
        cx.notify();
    }

    fn apply_typography_change(&mut self, cx: &mut Context<Self>) {
        self.settings.sanitize();
        let _ = self.settings.save();
        self.rebuild_all_heights();
        cx.notify();
    }

    fn pick_custom_temp_dir(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut dialog = rfd::FileDialog::new().set_title("选择自定义临时与缓存目录");
        let current = settings::effective_temp_dir();
        if current.is_dir() {
            dialog = dialog.set_directory(current);
        }
        let Some(dir) = dialog.pick_folder() else {
            return;
        };
        let path_str = dir.to_string_lossy().into_owned();
        self.settings.custom_temp_dir = path_str.clone();
        self.settings_inputs
            .temp_dir
            .update(cx, |s, cx| s.set_value(path_str, &mut *window, cx));
        self.save_settings_with_toast(true, cx);
        self.refresh_settings_cache_stats();
    }

    fn test_current_image_bed(&mut self, cx: &mut Context<Self>) {
        if self.settings_testing_bed {
            return;
        }
        let provider = match self.settings_bed_tab {
            0 => ImageBedProvider::Github,
            1 => ImageBedProvider::TencentCos,
            2 => ImageBedProvider::AliyunOss,
            _ => ImageBedProvider::CustomWeb,
        };
        let mut test_cfg = self.settings.clone();
        test_cfg.sanitize();
        test_cfg.image_bed_provider = provider;
        let label = provider.label();

        self.settings_testing_bed = true;
        self.settings_test_url = None;
        self.settings_test_status = Some((format!("⏳ 正在向 {label} 上传 1×1 测试图…"), false));
        cx.notify();

        let executor = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            let res = executor
                .spawn(async move {
                    let png = uploader::tiny_test_png_bytes();
                    uploader::upload_image_bytes(&test_cfg, "png", &png)
                })
                .await;

            this.update(cx, |this, cx| {
                this.settings_testing_bed = false;
                match res {
                    Ok(url) => {
                        this.settings_test_url = Some(url.clone());
                        this.settings_test_status =
                            Some((format!("✓ {label} 上传成功！返回链接：{url}"), false));
                    }
                    Err(err) => {
                        this.settings_test_url = None;
                        this.settings_test_status = Some((format!("✗ {err}"), true));
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// 仅在设置弹窗打开时同步单行文本输入内容至 `self.settings`，清洗回车换行。
    fn sync_settings_inputs_in_render(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.settings_open {
            return;
        }
        if sync_single_line_input(
            &self.settings_inputs.font_family,
            &mut self.settings.font_family,
            window,
            cx,
        ) {
            self.rebuild_all_heights();
        }
        if sync_single_line_input(
            &self.settings_inputs.temp_dir,
            &mut self.settings.custom_temp_dir,
            window,
            cx,
        ) {
            settings::sync_runtime_temp_dir(&self.settings.custom_temp_dir);
            self.refresh_settings_cache_stats();
        }
        sync_single_line_input(
            &self.settings_inputs.gh_owner,
            &mut self.settings.github.owner,
            window,
            cx,
        );
        sync_single_line_input(
            &self.settings_inputs.gh_repo,
            &mut self.settings.github.repo,
            window,
            cx,
        );
        sync_single_line_input(
            &self.settings_inputs.gh_branch,
            &mut self.settings.github.branch,
            window,
            cx,
        );
        sync_single_line_input(
            &self.settings_inputs.gh_token,
            &mut self.settings.github.token,
            window,
            cx,
        );
        sync_single_line_input(
            &self.settings_inputs.gh_prefix,
            &mut self.settings.github.path_prefix,
            window,
            cx,
        );
        sync_single_line_input(
            &self.settings_inputs.gh_domain,
            &mut self.settings.github.custom_domain,
            window,
            cx,
        );
        sync_single_line_input(
            &self.settings_inputs.cos_secret_id,
            &mut self.settings.tencent_cos.secret_id,
            window,
            cx,
        );
        sync_single_line_input(
            &self.settings_inputs.cos_secret_key,
            &mut self.settings.tencent_cos.secret_key,
            window,
            cx,
        );
        sync_single_line_input(
            &self.settings_inputs.cos_bucket,
            &mut self.settings.tencent_cos.bucket,
            window,
            cx,
        );
        sync_single_line_input(
            &self.settings_inputs.cos_region,
            &mut self.settings.tencent_cos.region,
            window,
            cx,
        );
        sync_single_line_input(
            &self.settings_inputs.cos_prefix,
            &mut self.settings.tencent_cos.path_prefix,
            window,
            cx,
        );
        sync_single_line_input(
            &self.settings_inputs.cos_domain,
            &mut self.settings.tencent_cos.custom_domain,
            window,
            cx,
        );
        sync_single_line_input(
            &self.settings_inputs.cos_url_suffix,
            &mut self.settings.tencent_cos.url_suffix,
            window,
            cx,
        );
        sync_single_line_input(
            &self.settings_inputs.oss_ak_id,
            &mut self.settings.aliyun_oss.access_key_id,
            window,
            cx,
        );
        sync_single_line_input(
            &self.settings_inputs.oss_ak_secret,
            &mut self.settings.aliyun_oss.access_key_secret,
            window,
            cx,
        );
        sync_single_line_input(
            &self.settings_inputs.oss_bucket,
            &mut self.settings.aliyun_oss.bucket,
            window,
            cx,
        );
        sync_single_line_input(
            &self.settings_inputs.oss_endpoint,
            &mut self.settings.aliyun_oss.endpoint,
            window,
            cx,
        );
        sync_single_line_input(
            &self.settings_inputs.oss_prefix,
            &mut self.settings.aliyun_oss.path_prefix,
            window,
            cx,
        );
        sync_single_line_input(
            &self.settings_inputs.oss_domain,
            &mut self.settings.aliyun_oss.custom_domain,
            window,
            cx,
        );
        sync_single_line_input(
            &self.settings_inputs.oss_url_suffix,
            &mut self.settings.aliyun_oss.url_suffix,
            window,
            cx,
        );
        sync_single_line_input(
            &self.settings_inputs.web_api_url,
            &mut self.settings.custom_web.api_url,
            window,
            cx,
        );
        sync_single_line_input(
            &self.settings_inputs.web_post_param,
            &mut self.settings.custom_web.post_param,
            window,
            cx,
        );
        sync_single_line_input(
            &self.settings_inputs.web_json_path,
            &mut self.settings.custom_web.json_path,
            window,
            cx,
        );
        sync_single_line_input(
            &self.settings_inputs.web_headers,
            &mut self.settings.custom_web.custom_headers,
            window,
            cx,
        );
        sync_single_line_input(
            &self.settings_inputs.web_body,
            &mut self.settings.custom_web.custom_body,
            window,
            cx,
        );
    }

    fn settings_nav_item(
        &self,
        tab_id: u8,
        icon: IconName,
        title: &'static str,
        subtitle: &'static str,
        t: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let active = self.settings_tab == tab_id;
        let mut row = div()
            .id(("settings-nav", tab_id as usize))
            .w_full()
            .px(px(10.0))
            .py(px(9.0))
            .rounded(px(9.0))
            .border_1()
            .border_color(rgb(if active {
                t.accent
            } else {
                t.bg_sidebar
            }))
            .bg(rgb(if active {
                t.accent_soft_bg
            } else {
                t.bg_sidebar
            }))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(10.0))
            .cursor_pointer()
            .hover(move |s| {
                s.bg(rgb(if active {
                    t.accent_soft_bg
                } else {
                    t.bg_hover
                }))
            })
            .on_click(cx.listener(move |this, _ev: &ClickEvent, _window, cx| {
                this.settings_tab = tab_id;
                if tab_id == 1 {
                    this.refresh_settings_cache_stats();
                }
                cx.notify();
            }))
            .child(
                div()
                    .w(px(28.0))
                    .h(px(28.0))
                    .flex_shrink_0()
                    .rounded(px(7.0))
                    .border_1()
                    .border_color(rgb(if active {
                        t.accent
                    } else {
                        t.border_hairline
                    }))
                    .bg(rgb(if active {
                        t.accent
                    } else {
                        t.bg_elevated
                    }))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        Icon::new(icon).xsmall().text_color(rgb(if active {
                            0xFFFF_FFFF
                        } else {
                            t.text_secondary
                        })),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(1.5))
                    .child(
                        div()
                            .text_size(px(12.5))
                            .font_weight(if active {
                                FontWeight::SEMIBOLD
                            } else {
                                FontWeight::MEDIUM
                            })
                            .text_color(rgb(if active {
                                t.text_primary
                            } else {
                                t.text_secondary
                            }))
                            .child(title),
                    )
                    .child(
                        div()
                            .text_size(px(10.0))
                            .text_color(rgb(if active {
                                t.accent_bar
                            } else {
                                t.text_muted
                            }))
                            .child(subtitle),
                    ),
            );
        if active {
            row = row.child(
                Icon::new(IconName::ChevronRight)
                    .xsmall()
                    .text_color(rgb(t.accent_bar)),
            );
        }
        row.into_any_element()
    }

    fn settings_input_field(
        &self,
        label: &'static str,
        hint: &'static str,
        icon: IconName,
        entity: &Entity<InputState>,
        is_secret: bool,
        t: Theme,
    ) -> AnyElement {
        let mut input_el = Input::new(entity)
            .h(px(30.0))
            .appearance(false)
            .bordered(false)
            .focus_bordered(false);
        if is_secret {
            input_el = input_el.mask_toggle();
        } else {
            input_el = input_el.cleanable(true);
        }

        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(5.0))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .child(
                        div()
                            .text_size(px(11.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(t.text_primary))
                            .child(label),
                    )
                    .child(
                        div()
                            .text_size(px(10.0))
                            .text_color(rgb(t.text_muted))
                            .child(hint),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .h(px(34.0))
                    .px(px(10.0))
                    .rounded(px(7.0))
                    .border_1()
                    .border_color(rgb(t.border_subtle))
                    .bg(rgb(t.bg_canvas))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(Icon::new(icon).xsmall().text_color(rgb(t.text_muted)))
                    .child(div().flex_1().min_w_0().child(input_el)),
            )
            .into_any_element()
    }

    fn settings_theme_card(
        &self,
        is_dark_card: bool,
        title: &'static str,
        subtitle: &'static str,
        t: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let active = self.dark == is_dark_card;
        let preview_t = if is_dark_card {
            Theme::dark()
        } else {
            Theme::light()
        };
        let icon = if is_dark_card {
            IconName::Moon
        } else {
            IconName::Sun
        };
        let idx = usize::from(!is_dark_card);

        div()
            .id(("theme-card", idx))
            .flex_1()
            .min_w_0()
            .p(px(11.0))
            .rounded(px(10.0))
            .border_1()
            .border_color(rgb(if active {
                t.accent
            } else {
                t.border_hairline
            }))
            .bg(rgb(if active {
                t.accent_soft_bg
            } else {
                t.bg_elevated
            }))
            .flex()
            .flex_col()
            .gap(px(9.0))
            .cursor_pointer()
            .hover(move |s| {
                s.bg(rgb(if active {
                    t.accent_soft_bg
                } else {
                    t.bg_hover
                }))
            })
            .on_click(cx.listener(move |this, _ev: &ClickEvent, _window, cx| {
                this.set_dark_mode(is_dark_card, cx);
            }))
            // 迷你编辑器窗体示意图
            .child(
                div()
                    .w_full()
                    .h(px(48.0))
                    .rounded(px(6.0))
                    .border_1()
                    .border_color(rgb(preview_t.border_subtle))
                    .bg(rgb(preview_t.bg_canvas))
                    .flex()
                    .flex_row()
                    .overflow_hidden()
                    // 迷你侧栏
                    .child(
                        div()
                            .w(px(52.0))
                            .h_full()
                            .bg(rgb(preview_t.bg_sidebar))
                            .p(px(6.0))
                            .flex()
                            .flex_col()
                            .gap(px(4.0))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .gap(px(3.0))
                                    .child(div().w(px(4.5)).h(px(4.5)).rounded(px(3.0)).bg(rgb(preview_t.danger)))
                                    .child(div().w(px(4.5)).h(px(4.5)).rounded(px(3.0)).bg(rgb(preview_t.amber)))
                                    .child(div().w(px(4.5)).h(px(4.5)).rounded(px(3.0)).bg(rgb(preview_t.emerald))),
                            )
                            .child(
                                div()
                                    .mt(px(3.0))
                                    .w(px(34.0))
                                    .h(px(4.0))
                                    .rounded(px(2.0))
                                    .bg(rgb(preview_t.accent_bar)),
                            )
                            .child(
                                div()
                                    .w(px(28.0))
                                    .h(px(3.5))
                                    .rounded(px(2.0))
                                    .bg(rgb(preview_t.border_subtle)),
                            )
                            .child(
                                div()
                                    .w(px(22.0))
                                    .h(px(3.5))
                                    .rounded(px(2.0))
                                    .bg(rgb(preview_t.border_hairline)),
                            ),
                    )
                    .child(div().w(px(1.0)).h_full().bg(rgb(preview_t.border_hairline)))
                    // 迷你正文画布
                    .child(
                        div()
                            .flex_1()
                            .h_full()
                            .px(px(10.0))
                            .py(px(7.0))
                            .flex()
                            .flex_col()
                            .justify_center()
                            .gap(px(5.0))
                            .child(
                                div()
                                    .w(px(74.0))
                                    .h(px(5.5))
                                    .rounded(px(2.5))
                                    .bg(rgb(preview_t.text_primary)),
                            )
                            .child(
                                div()
                                    .w_full()
                                    .h(px(14.0))
                                    .px(px(6.0))
                                    .rounded(px(4.0))
                                    .border_1()
                                    .border_color(rgb(preview_t.accent))
                                    .bg(rgb(preview_t.bg_active_block))
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(5.0))
                                    .child(
                                        div()
                                            .w(px(2.5))
                                            .h(px(8.0))
                                            .rounded(px(1.5))
                                            .bg(rgb(preview_t.accent_bar)),
                                    )
                                    .child(
                                        div()
                                            .w(px(86.0))
                                            .h(px(3.5))
                                            .rounded(px(2.0))
                                            .bg(rgb(preview_t.text_secondary)),
                                    ),
                            )
                            .child(
                                div()
                                    .w(px(96.0))
                                    .h(px(3.5))
                                    .rounded(px(2.0))
                                    .bg(rgb(preview_t.text_muted)),
                            ),
                    ),
            )
            // 底部标题与激活徽标
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(7.0))
                            .child(
                                Icon::new(icon).small().text_color(rgb(if active {
                                    t.accent_bar
                                } else {
                                    t.text_secondary
                                })),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(1.0))
                                    .child(
                                        div()
                                            .text_size(px(12.0))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(t.text_primary))
                                            .child(title),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(10.0))
                                            .text_color(rgb(t.text_muted))
                                            .child(subtitle),
                                    ),
                            ),
                    )
                    .child(if active {
                        Icon::new(IconName::CircleCheck)
                            .small()
                            .text_color(rgb(t.accent_bar))
                            .into_any_element()
                    } else {
                        div()
                            .w(px(14.0))
                            .h(px(14.0))
                            .rounded(px(7.0))
                            .border_1()
                            .border_color(rgb(t.border_subtle))
                            .into_any_element()
                    }),
            )
            .into_any_element()
    }

    fn settings_provider_card(
        &self,
        index: usize,
        provider: ImageBedProvider,
        icon: IconName,
        protocol: &'static str,
        desc: &'static str,
        t: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let active = self.settings.image_bed_provider == provider;
        div()
            .id(("bed-card", index))
            .flex_1()
            .min_w_0()
            .p(px(12.0))
            .rounded(px(10.0))
            .border_1()
            .border_color(rgb(if active {
                t.accent
            } else {
                t.border_hairline
            }))
            .bg(rgb(if active {
                t.accent_soft_bg
            } else {
                t.bg_elevated
            }))
            .flex()
            .flex_col()
            .gap(px(6.0))
            .cursor_pointer()
            .hover(move |s| {
                s.bg(rgb(if active {
                    t.accent_soft_bg
                } else {
                    t.bg_hover
                }))
            })
            .on_click(cx.listener(move |this, _ev: &ClickEvent, _window, cx| {
                this.settings.image_bed_provider = provider;
                match provider {
                    ImageBedProvider::Github => this.settings_bed_tab = 0,
                    ImageBedProvider::TencentCos => this.settings_bed_tab = 1,
                    ImageBedProvider::AliyunOss => this.settings_bed_tab = 2,
                    ImageBedProvider::CustomWeb => this.settings_bed_tab = 3,
                    ImageBedProvider::Local => {}
                }
                this.save_settings_with_toast(false, cx);
            }))
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .w(px(28.0))
                                    .h(px(28.0))
                                    .flex_shrink_0()
                                    .rounded(px(7.0))
                                    .bg(rgb(if active {
                                        t.accent
                                    } else {
                                        t.bg_canvas
                                    }))
                                    .border_1()
                                    .border_color(rgb(if active {
                                        t.accent
                                    } else {
                                        t.border_hairline
                                    }))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(
                                        Icon::new(icon).xsmall().text_color(rgb(if active {
                                            0xFFFF_FFFF
                                        } else {
                                            t.text_secondary
                                        })),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(1.0))
                                    .child(
                                        div()
                                            .text_size(px(12.0))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(t.text_primary))
                                            .child(provider.label()),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(9.5))
                                            .text_color(rgb(if active {
                                                t.accent_bar
                                            } else {
                                                t.text_muted
                                            }))
                                            .child(protocol),
                                    ),
                            ),
                    )
                    .child(if active {
                        Icon::new(IconName::CircleCheck)
                            .small()
                            .text_color(rgb(t.emerald))
                            .into_any_element()
                    } else {
                        div()
                            .w(px(14.0))
                            .h(px(14.0))
                            .rounded(px(7.0))
                            .border_1()
                            .border_color(rgb(t.border_subtle))
                            .into_any_element()
                    }),
            )
            .child(
                div()
                    .text_size(px(10.5))
                    .line_height(px(15.0))
                    .text_color(rgb(t.text_secondary))
                    .child(desc),
            )
            .into_any_element()
    }

    fn settings_path_row(
        &self,
        row_id: usize,
        label: &'static str,
        path_value: String,
        t: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let copy_val = path_value.clone();
        div()
            .w_full()
            .px(px(14.0))
            .py(px(11.0))
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(12.0))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .child(
                        div()
                            .text_size(px(11.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(t.text_muted))
                            .child(label),
                    )
                    .child(
                        div()
                            .w_full()
                            .px(px(8.0))
                            .py(px(4.5))
                            .rounded(px(5.0))
                            .bg(rgb(t.bg_code_inline))
                            .text_size(px(11.0))
                            .line_height(px(16.0))
                            .text_color(rgb(t.text_primary))
                            .child(StyledText::new(path_value)),
                    ),
            )
            .child(
                div()
                    .id(("copy-path-btn", row_id))
                    .flex_shrink_0()
                    .h(px(28.0))
                    .px(px(10.0))
                    .rounded(px(6.0))
                    .border_1()
                    .border_color(rgb(t.border_subtle))
                    .bg(rgb(t.bg_canvas))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(5.0))
                    .text_size(px(11.0))
                    .text_color(rgb(t.text_secondary))
                    .cursor_pointer()
                    .hover(move |s| s.bg(rgb(t.bg_hover)))
                    .on_click(cx.listener(move |this, _ev: &ClickEvent, _window, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(copy_val.clone()));
                        this.show_toast("✓ 已复制路径到剪贴板", false);
                        cx.notify();
                    }))
                    .child(Icon::new(IconName::Copy).xsmall().text_color(rgb(t.text_muted)))
                    .child("复制"),
            )
            .into_any_element()
    }

    fn settings_modal_overlay(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme();
        let tm = self.settings.typography_metrics();

        let (page_title, page_desc) = match self.settings_tab {
            0 => (
                "外观与排版",
                "自定义界面主题、正文字体族与阅读韵律，所有调整实时重算虚拟列表行高",
            ),
            1 => (
                "存储与缓存",
                "管理远程图片本地磁盘缓存池、未保存草稿图片落盘目录与本机配置文件",
            ),
            _ => (
                "云端图床服务",
                "粘贴、拖入或插入图片时后台静默上传并替换为公网链接，失败自动回退本地",
            ),
        };

        let body_content: AnyElement = match self.settings_tab {
            // Tab 0：外观与排版
            0 => {
                // 1) 正文字体标本 2×4 网格（按操作系统优先呈现原生与常见安装字体）
                #[cfg(target_os = "linux")]
                let font_presets: [(&str, &str, &str); 8] = [
                    ("系统默认", "跟随系统 UI", ""),
                    ("Noto 黑体", "Linux 中文首选", "Noto Sans CJK SC"),
                    ("思源黑体", "现代无衬线", "Source Han Sans SC"),
                    ("文泉驿微米黑", "开源屏显黑体", "WenQuanYi Micro Hei"),
                    ("Noto 宋体", "书刊衬线体", "Noto Serif CJK SC"),
                    ("霞鹜文楷", "温润人文楷书", "LXGW WenKai"),
                    ("Ubuntu", "Ubuntu 原生", "Ubuntu"),
                    ("JetBrains Mono", "极客等宽字体", "JetBrains Mono"),
                ];
                #[cfg(target_os = "macos")]
                let font_presets: [(&str, &str, &str); 8] = [
                    ("系统默认", "跟随系统 UI", ""),
                    ("苹方黑体", "macOS 原生", "PingFang SC"),
                    ("冬青黑体", "日系清晰黑体", "Hiragino Sans GB"),
                    ("华文宋体", "macOS 书刊宋体", "Songti SC"),
                    ("霞鹜文楷", "温润人文楷书", "LXGW WenKai"),
                    ("思源黑体", "现代无衬线", "Source Han Sans SC"),
                    ("Inter", "西文现代几何", "Inter"),
                    ("JetBrains Mono", "极客等宽字体", "JetBrains Mono"),
                ];
                #[cfg(not(any(target_os = "linux", target_os = "macos")))]
                let font_presets: [(&str, &str, &str); 8] = [
                    ("系统默认", "跟随系统 UI", ""),
                    ("微软雅黑", "清晰屏显黑体", "Microsoft YaHei"),
                    ("霞鹜文楷", "温润人文楷书", "LXGW WenKai"),
                    ("思源黑体", "现代无衬线", "Source Han Sans SC"),
                    ("思源宋体", "典雅书刊宋体", "Source Han Serif SC"),
                    ("苹方黑体", "macOS 原生", "PingFang SC"),
                    ("Inter", "西文现代几何", "Inter"),
                    ("JetBrains Mono", "极客等宽字体", "JetBrains Mono"),
                ];
                let mut font_row_top = div().w_full().flex().flex_row().gap(px(8.0));
                let mut font_row_bottom = div().w_full().flex().flex_row().gap(px(8.0));
                for (fi, &(title, style_tag, fam)) in font_presets.iter().enumerate() {
                    let active = self.settings.font_family.trim().eq_ignore_ascii_case(fam);
                    let fam_owned = fam.to_owned();
                    let mut glyph = div()
                        .w(px(30.0))
                        .h(px(30.0))
                        .flex_shrink_0()
                        .rounded(px(6.0))
                        .bg(rgb(if active { t.accent } else { t.bg_frame }))
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(12.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(if active {
                            0xFFFF_FFFF
                        } else {
                            t.text_primary
                        }))
                        .child("永");
                    if !fam.is_empty() {
                        glyph = glyph.font_family(SharedString::from(fam));
                    }
                    let card = div()
                        .id(("font-specimen", fi))
                        .flex_1()
                        .min_w_0()
                        .p(px(8.0))
                        .rounded(px(8.0))
                        .border_1()
                        .border_color(rgb(if active {
                            t.accent
                        } else {
                            t.border_hairline
                        }))
                        .bg(rgb(if active {
                            t.accent_soft_bg
                        } else {
                            t.bg_canvas
                        }))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .cursor_pointer()
                        .hover(move |s| {
                            s.bg(rgb(if active {
                                t.accent_soft_bg
                            } else {
                                t.bg_hover
                            }))
                        })
                        .on_click(cx.listener(move |this, _ev: &ClickEvent, window, cx| {
                            this.settings.font_family = fam_owned.clone();
                            this.settings_inputs.font_family.update(cx, |s, cx| {
                                s.set_value(fam_owned.clone(), &mut *window, cx)
                            });
                            this.apply_typography_change(cx);
                        }))
                        .child(glyph)
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .overflow_hidden()
                                .flex()
                                .flex_col()
                                .gap(px(1.0))
                                .child(
                                    div()
                                        .text_size(px(11.5))
                                        .font_weight(if active {
                                            FontWeight::SEMIBOLD
                                        } else {
                                            FontWeight::MEDIUM
                                        })
                                        .text_color(rgb(if active {
                                            t.accent_bar
                                        } else {
                                            t.text_primary
                                        }))
                                        .child(title),
                                )
                                .child(
                                    div()
                                        .text_size(px(9.5))
                                        .text_color(rgb(t.text_muted))
                                        .child(style_tag),
                                ),
                        );
                    if fi < 4 {
                        font_row_top = font_row_top.child(card);
                    } else {
                        font_row_bottom = font_row_bottom.child(card);
                    }
                }

                // 2) 字号分段控件 + 一体化步进胶囊
                let size_presets: [(&str, f32); 5] = [
                    ("13", 13.0),
                    ("14.5", 14.5),
                    ("16", 16.0),
                    ("18", 18.0),
                    ("20", 20.0),
                ];
                let mut fs_track = div()
                    .p(px(2.5))
                    .rounded(px(7.0))
                    .bg(rgb(t.bg_frame))
                    .border_1()
                    .border_color(rgb(t.border_hairline))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(2.0));
                for (si, (lbl, val)) in size_presets.iter().enumerate() {
                    let active = (tm.font_size - *val).abs() < 0.05;
                    let v = *val;
                    fs_track = fs_track.child(
                        div()
                            .id(("fs-seg", si))
                            .px(px(8.5))
                            .py(px(3.5))
                            .rounded(px(5.0))
                            .bg(rgb(if active { t.accent } else { t.bg_frame }))
                            .text_size(px(10.5))
                            .font_weight(if active {
                                FontWeight::SEMIBOLD
                            } else {
                                FontWeight::NORMAL
                            })
                            .text_color(rgb(if active {
                                0xFFFF_FFFF
                            } else {
                                t.text_secondary
                            }))
                            .cursor_pointer()
                            .hover(move |s| {
                                s.bg(rgb(if active { t.accent } else { t.bg_hover }))
                            })
                            .on_click(cx.listener(move |this, _ev: &ClickEvent, _window, cx| {
                                this.settings.font_size = v;
                                this.apply_typography_change(cx);
                            }))
                            .child(*lbl),
                    );
                }
                let fs_stepper = div()
                    .h(px(27.0))
                    .rounded(px(7.0))
                    .bg(rgb(t.bg_frame))
                    .border_1()
                    .border_color(rgb(t.border_subtle))
                    .flex()
                    .flex_row()
                    .items_center()
                    .overflow_hidden()
                    .child(
                        div()
                            .id("fs-dec")
                            .w(px(26.0))
                            .h_full()
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .hover(move |s| s.bg(rgb(t.bg_hover)))
                            .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                                this.settings.font_size = (this.settings.font_size - 0.5).max(11.0);
                                this.apply_typography_change(cx);
                            }))
                            .child(Icon::new(IconName::Minus).xsmall().text_color(rgb(t.text_secondary))),
                    )
                    .child(div().w(px(1.0)).h_full().bg(rgb(t.border_hairline)))
                    .child(
                        div()
                            .min_w(px(54.0))
                            .px(px(6.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(px(11.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(t.accent_bar))
                            .child(format!("{:.1} px", tm.font_size)),
                    )
                    .child(div().w(px(1.0)).h_full().bg(rgb(t.border_hairline)))
                    .child(
                        div()
                            .id("fs-inc")
                            .w(px(26.0))
                            .h_full()
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .hover(move |s| s.bg(rgb(t.bg_hover)))
                            .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                                this.settings.font_size = (this.settings.font_size + 0.5).min(26.0);
                                this.apply_typography_change(cx);
                            }))
                            .child(Icon::new(IconName::Plus).xsmall().text_color(rgb(t.text_secondary))),
                    );

                // 3) 字重分段控件
                let weights: [(&str, u16); 5] = [
                    ("300 细体", 300),
                    ("400 常规", 400),
                    ("500 中等", 500),
                    ("600 半粗", 600),
                    ("700 粗体", 700),
                ];
                let mut fw_track = div()
                    .p(px(2.5))
                    .rounded(px(7.0))
                    .bg(rgb(t.bg_frame))
                    .border_1()
                    .border_color(rgb(t.border_hairline))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(2.0));
                for (wi, (lbl, w)) in weights.iter().enumerate() {
                    let active = tm.font_weight == *w;
                    let wv = *w;
                    fw_track = fw_track.child(
                        div()
                            .id(("fw-seg", wi))
                            .px(px(9.5))
                            .py(px(3.5))
                            .rounded(px(5.0))
                            .bg(rgb(if active { t.accent } else { t.bg_frame }))
                            .text_size(px(10.5))
                            .font_weight(gpui_font_weight(wv))
                            .text_color(rgb(if active {
                                0xFFFF_FFFF
                            } else {
                                t.text_secondary
                            }))
                            .cursor_pointer()
                            .hover(move |s| {
                                s.bg(rgb(if active { t.accent } else { t.bg_hover }))
                            })
                            .on_click(cx.listener(move |this, _ev: &ClickEvent, _window, cx| {
                                this.settings.font_weight = wv;
                                this.apply_typography_change(cx);
                            }))
                            .child(*lbl),
                    );
                }

                // 4) 行高倍率分段控件 + 步进胶囊
                let lh_presets: [(&str, f32); 4] = [
                    ("1.35×", 1.35),
                    ("1.55×", 1.55),
                    ("1.75×", 1.75),
                    ("2.00×", 2.00),
                ];
                let mut lh_track = div()
                    .p(px(2.5))
                    .rounded(px(7.0))
                    .bg(rgb(t.bg_frame))
                    .border_1()
                    .border_color(rgb(t.border_hairline))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(2.0));
                for (li, (lbl, val)) in lh_presets.iter().enumerate() {
                    let active = (tm.line_height_scale - *val).abs() < 0.02;
                    let v = *val;
                    lh_track = lh_track.child(
                        div()
                            .id(("lh-seg", li))
                            .px(px(9.0))
                            .py(px(3.5))
                            .rounded(px(5.0))
                            .bg(rgb(if active { t.accent } else { t.bg_frame }))
                            .text_size(px(10.5))
                            .font_weight(if active {
                                FontWeight::SEMIBOLD
                            } else {
                                FontWeight::NORMAL
                            })
                            .text_color(rgb(if active {
                                0xFFFF_FFFF
                            } else {
                                t.text_secondary
                            }))
                            .cursor_pointer()
                            .hover(move |s| {
                                s.bg(rgb(if active { t.accent } else { t.bg_hover }))
                            })
                            .on_click(cx.listener(move |this, _ev: &ClickEvent, _window, cx| {
                                this.settings.line_height_scale = v;
                                this.apply_typography_change(cx);
                            }))
                            .child(*lbl),
                    );
                }
                let lh_stepper = div()
                    .h(px(27.0))
                    .rounded(px(7.0))
                    .bg(rgb(t.bg_frame))
                    .border_1()
                    .border_color(rgb(t.border_subtle))
                    .flex()
                    .flex_row()
                    .items_center()
                    .overflow_hidden()
                    .child(
                        div()
                            .id("lh-dec")
                            .w(px(26.0))
                            .h_full()
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .hover(move |s| s.bg(rgb(t.bg_hover)))
                            .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                                this.settings.line_height_scale =
                                    (this.settings.line_height_scale - 0.05).max(1.15);
                                this.apply_typography_change(cx);
                            }))
                            .child(Icon::new(IconName::Minus).xsmall().text_color(rgb(t.text_secondary))),
                    )
                    .child(div().w(px(1.0)).h_full().bg(rgb(t.border_hairline)))
                    .child(
                        div()
                            .min_w(px(54.0))
                            .px(px(6.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(px(11.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(t.accent_bar))
                            .child(format!("{:.2}×", tm.line_height_scale)),
                    )
                    .child(div().w(px(1.0)).h_full().bg(rgb(t.border_hairline)))
                    .child(
                        div()
                            .id("lh-inc")
                            .w(px(26.0))
                            .h_full()
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .hover(move |s| s.bg(rgb(t.bg_hover)))
                            .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                                this.settings.line_height_scale =
                                    (this.settings.line_height_scale + 0.05).min(2.40);
                                this.apply_typography_change(cx);
                            }))
                            .child(Icon::new(IconName::Plus).xsmall().text_color(rgb(t.text_secondary))),
                    );

                // 5) 段间距分段控件 + 步进胶囊
                let gap_presets: [(&str, f32); 5] = [
                    ("2", 2.0),
                    ("6", 6.0),
                    ("12", 12.0),
                    ("18", 18.0),
                    ("24", 24.0),
                ];
                let mut pg_track = div()
                    .p(px(2.5))
                    .rounded(px(7.0))
                    .bg(rgb(t.bg_frame))
                    .border_1()
                    .border_color(rgb(t.border_hairline))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(2.0));
                for (gi, (lbl, val)) in gap_presets.iter().enumerate() {
                    let active = (tm.paragraph_gap - *val).abs() < 0.5;
                    let v = *val;
                    pg_track = pg_track.child(
                        div()
                            .id(("pg-seg", gi))
                            .px(px(8.5))
                            .py(px(3.5))
                            .rounded(px(5.0))
                            .bg(rgb(if active { t.accent } else { t.bg_frame }))
                            .text_size(px(10.5))
                            .font_weight(if active {
                                FontWeight::SEMIBOLD
                            } else {
                                FontWeight::NORMAL
                            })
                            .text_color(rgb(if active {
                                0xFFFF_FFFF
                            } else {
                                t.text_secondary
                            }))
                            .cursor_pointer()
                            .hover(move |s| {
                                s.bg(rgb(if active { t.accent } else { t.bg_hover }))
                            })
                            .on_click(cx.listener(move |this, _ev: &ClickEvent, _window, cx| {
                                this.settings.paragraph_gap = v;
                                this.apply_typography_change(cx);
                            }))
                            .child(*lbl),
                    );
                }
                let pg_stepper = div()
                    .h(px(27.0))
                    .rounded(px(7.0))
                    .bg(rgb(t.bg_frame))
                    .border_1()
                    .border_color(rgb(t.border_subtle))
                    .flex()
                    .flex_row()
                    .items_center()
                    .overflow_hidden()
                    .child(
                        div()
                            .id("pg-dec")
                            .w(px(26.0))
                            .h_full()
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .hover(move |s| s.bg(rgb(t.bg_hover)))
                            .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                                this.settings.paragraph_gap =
                                    (this.settings.paragraph_gap - 2.0).max(0.0);
                                this.apply_typography_change(cx);
                            }))
                            .child(Icon::new(IconName::Minus).xsmall().text_color(rgb(t.text_secondary))),
                    )
                    .child(div().w(px(1.0)).h_full().bg(rgb(t.border_hairline)))
                    .child(
                        div()
                            .min_w(px(54.0))
                            .px(px(6.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(px(11.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(t.accent_bar))
                            .child(format!("{:.0} px", tm.paragraph_gap)),
                    )
                    .child(div().w(px(1.0)).h_full().bg(rgb(t.border_hairline)))
                    .child(
                        div()
                            .id("pg-inc")
                            .w(px(26.0))
                            .h_full()
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .hover(move |s| s.bg(rgb(t.bg_hover)))
                            .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                                this.settings.paragraph_gap =
                                    (this.settings.paragraph_gap + 2.0).min(32.0);
                                this.apply_typography_change(cx);
                            }))
                            .child(Icon::new(IconName::Plus).xsmall().text_color(rgb(t.text_secondary))),
                    );

                // 6) 带微窗顶栏的实时排版样张卡片
                let active_font_label = if self.settings.font_family.trim().is_empty() {
                    "System UI".to_owned()
                } else {
                    self.settings.font_family.trim().to_owned()
                };
                let (h3_sz, h3_lh) = tm.heading_metrics(3);
                let mut specimen_body = div()
                    .w_full()
                    .p(px(16.0))
                    .flex()
                    .flex_col()
                    .gap(px(tm.paragraph_gap.clamp(2.0, 28.0)))
                    .child(
                        div()
                            .text_size(px(h3_sz))
                            .line_height(px(h3_lh))
                            .font_weight(FontWeight::BOLD)
                            .text_color(rgb(t.text_primary))
                            .child("排版韵律与高分屏阅读体验"),
                    )
                    .child(
                        div()
                            .text_size(px(tm.body_size()))
                            .line_height(px(tm.body_line_h()))
                            .font_weight(gpui_font_weight(tm.font_weight))
                            .text_color(rgb(t.text_primary))
                            .child(StyledText::new(
                                "Velo-MD 采用视口级虚拟列表与即时度量引擎，调整字体、字号、字重、行高与段距时，50MB 长文档亦可在毫秒内完成精准重排。",
                            )),
                    )
                    .child(
                        div()
                            .text_size(px(tm.body_size()))
                            .line_height(px(tm.body_line_h()))
                            .font_weight(gpui_font_weight(tm.font_weight))
                            .text_color(rgb(t.text_secondary))
                            .child(StyledText::new(
                                "The quick brown fox jumps over the lazy dog · E = mc² · 2026-12-11",
                            )),
                    );
                if !self.settings.font_family.trim().is_empty() {
                    specimen_body = specimen_body.font_family(SharedString::from(
                        self.settings.font_family.trim().to_owned(),
                    ));
                }

                let metric_row = |title: &'static str, hint: &'static str, right: AnyElement| {
                    div()
                        .w_full()
                        .px(px(14.0))
                        .py(px(11.0))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(12.0))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(1.5))
                                .child(
                                    div()
                                        .text_size(px(12.0))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(t.text_primary))
                                        .child(title),
                                )
                                .child(
                                    div()
                                        .text_size(px(10.0))
                                        .text_color(rgb(t.text_muted))
                                        .child(hint),
                                ),
                        )
                        .child(right)
                };

                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(px(16.0))
                    // 区块一：界面主题卡片
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .flex_col()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
                                            .text_size(px(11.5))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(t.text_secondary))
                                            .child("界面主题"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(10.0))
                                            .text_color(rgb(t.text_muted))
                                            .child("快捷键 Ctrl+Shift+L 快速切换"),
                                    ),
                            )
                            .child(
                                div()
                                    .w_full()
                                    .flex()
                                    .flex_row()
                                    .gap(px(12.0))
                                    .child(self.settings_theme_card(
                                        true,
                                        "暗黑极客 · Dark Geek",
                                        "深邃蓝灰护眼画布与 Indigo 焦点光晕",
                                        t,
                                        cx,
                                    ))
                                    .child(self.settings_theme_card(
                                        false,
                                        "暖白纸感 · Warm Paper",
                                        "温润象牙白纸面质感，适合日间长文创作",
                                        t,
                                        cx,
                                    )),
                            ),
                    )
                    // 区块二：正文字体卡片
                    .child(
                        div()
                            .w_full()
                            .p(px(14.0))
                            .rounded(px(10.0))
                            .border_1()
                            .border_color(rgb(t.border_hairline))
                            .bg(rgb(t.bg_elevated))
                            .flex()
                            .flex_col()
                            .gap(px(10.0))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
                                            .text_size(px(12.0))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(t.text_primary))
                                            .child("正文字体族 (Font Family)"),
                                    )
                                    .child(
                                        div()
                                            .px(px(8.0))
                                            .py(px(2.0))
                                            .rounded(px(4.0))
                                            .bg(rgb(t.accent_soft_bg))
                                            .text_size(px(10.0))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(rgb(t.accent_bar))
                                            .child(active_font_label.clone()),
                                    ),
                            )
                            .child(font_row_top)
                            .child(font_row_bottom)
                            .child(self.settings_input_field(
                                "自定义本机已安装字体",
                                "留空跟随系统默认",
                                IconName::ALargeSmall,
                                &self.settings_inputs.font_family,
                                false,
                                t,
                            )),
                    )
                    // 区块三：排版度量分组表卡片
                    .child(
                        div()
                            .w_full()
                            .rounded(px(10.0))
                            .border_1()
                            .border_color(rgb(t.border_hairline))
                            .bg(rgb(t.bg_elevated))
                            .flex()
                            .flex_col()
                            .overflow_hidden()
                            .child(metric_row(
                                "正文字号",
                                "11.0 ~ 26.0 px · 标题等比缩放",
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(8.0))
                                    .child(fs_track)
                                    .child(fs_stepper)
                                    .into_any_element(),
                            ))
                            .child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)))
                            .child(metric_row(
                                "字重浓淡",
                                "300 Light ~ 700 Bold",
                                fw_track.into_any_element(),
                            ))
                            .child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)))
                            .child(metric_row(
                                "行高倍率",
                                "1.15× ~ 2.40× · 行间呼吸感",
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(8.0))
                                    .child(lh_track)
                                    .child(lh_stepper)
                                    .into_any_element(),
                            ))
                            .child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)))
                            .child(metric_row(
                                "段落间距",
                                "0 ~ 32 px · 块间垂直留白",
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(8.0))
                                    .child(pg_track)
                                    .child(pg_stepper)
                                    .into_any_element(),
                            )),
                    )
                    // 区块四：实时排版样张视窗
                    .child(
                        div()
                            .w_full()
                            .rounded(px(10.0))
                            .border_1()
                            .border_color(rgb(t.border_subtle))
                            .bg(rgb(t.bg_elevated))
                            .flex()
                            .flex_col()
                            .overflow_hidden()
                            .child(
                                div()
                                    .h(px(30.0))
                                    .px(px(12.0))
                                    .bg(rgb(t.bg_frame))
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(8.0))
                                            .child(
                                                div()
                                                    .flex()
                                                    .flex_row()
                                                    .gap(px(4.5))
                                                    .child(div().w(px(7.0)).h(px(7.0)).rounded(px(4.0)).bg(rgb(t.border_subtle)))
                                                    .child(div().w(px(7.0)).h(px(7.0)).rounded(px(4.0)).bg(rgb(t.border_subtle)))
                                                    .child(div().w(px(7.0)).h(px(7.0)).rounded(px(4.0)).bg(rgb(t.border_subtle))),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(10.0))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(rgb(t.text_muted))
                                                    .child("LIVE TYPOGRAPHY SPECIMEN · 实时排版样张"),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .px(px(7.0))
                                            .py(px(1.5))
                                            .rounded(px(4.0))
                                            .bg(rgb(t.bg_elevated))
                                            .text_size(px(10.0))
                                            .text_color(rgb(t.text_secondary))
                                            .child(format!(
                                                "{} · {:.1}px · W{} · {:.2}× · {:.0}px",
                                                active_font_label,
                                                tm.font_size,
                                                tm.font_weight,
                                                tm.line_height_scale,
                                                tm.paragraph_gap
                                            )),
                                    ),
                            )
                            .child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)))
                            .child(specimen_body),
                    )
                    .into_any_element()
            }

            // Tab 1：存储与缓存
            1 => {
                let effective = settings::effective_temp_dir().to_string_lossy().into_owned();
                let cfg_path = settings::config_file_path().to_string_lossy().into_owned();
                let has_custom = !self.settings.custom_temp_dir.trim().is_empty();
                let (cache_files, cache_bytes) = self.settings_cache_stats;

                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(px(14.0))
                    // 卡片 1：自定义临时目录
                    .child(
                        div()
                            .w_full()
                            .p(px(16.0))
                            .rounded(px(10.0))
                            .border_1()
                            .border_color(rgb(t.border_hairline))
                            .bg(rgb(t.bg_elevated))
                            .flex()
                            .flex_col()
                            .gap(px(12.0))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(10.0))
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(10.0))
                                            .child(
                                                div()
                                                    .w(px(32.0))
                                                    .h(px(32.0))
                                                    .rounded(px(8.0))
                                                    .bg(rgb(t.accent_soft_bg))
                                                    .flex()
                                                    .items_center()
                                                    .justify_center()
                                                    .child(
                                                        Icon::new(IconName::FolderOpen)
                                                            .small()
                                                            .text_color(rgb(t.accent_bar)),
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .flex()
                                                    .flex_col()
                                                    .gap(px(1.5))
                                                    .child(
                                                        div()
                                                            .text_size(px(12.5))
                                                            .font_weight(FontWeight::SEMIBOLD)
                                                            .text_color(rgb(t.text_primary))
                                                            .child("自定义临时与缓存目录"),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_size(px(10.5))
                                                            .text_color(rgb(t.text_muted))
                                                            .child("网络图片缓存、未保存文档剪贴板图片、打印临时页与压测缓存"),
                                                    ),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .px(px(8.0))
                                            .py(px(2.5))
                                            .rounded(px(5.0))
                                            .bg(rgb(if has_custom {
                                                t.emerald_soft_bg
                                            } else {
                                                t.bg_canvas
                                            }))
                                            .border_1()
                                            .border_color(rgb(if has_custom {
                                                t.emerald
                                            } else {
                                                t.border_hairline
                                            }))
                                            .text_size(px(10.0))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(if has_custom {
                                                t.emerald
                                            } else {
                                                t.text_muted
                                            }))
                                            .child(if has_custom { "自定义目录" } else { "跟随系统默认" }),
                                    ),
                            )
                            .child(self.settings_input_field(
                                "目录路径",
                                "留空自动回退系统临时目录",
                                IconName::Folder,
                                &self.settings_inputs.temp_dir,
                                false,
                                t,
                            ))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(8.0))
                                    .child(
                                        div()
                                            .id("temp-dir-browse")
                                            .h(px(30.0))
                                            .px(px(12.0))
                                            .rounded(px(7.0))
                                            .bg(rgb(t.accent))
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(6.0))
                                            .text_size(px(11.5))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(0xFFFF_FFFF))
                                            .cursor_pointer()
                                            .on_click(cx.listener(|this, _ev: &ClickEvent, window, cx| {
                                                this.pick_custom_temp_dir(window, cx);
                                            }))
                                            .child(
                                                Icon::new(IconName::FolderOpen)
                                                    .xsmall()
                                                    .text_color(rgb(0xFFFF_FFFF)),
                                            )
                                            .child("浏览选择文件夹..."),
                                    )
                                    .child(
                                        div()
                                            .id("temp-dir-reset")
                                            .h(px(30.0))
                                            .px(px(12.0))
                                            .rounded(px(7.0))
                                            .border_1()
                                            .border_color(rgb(t.border_subtle))
                                            .bg(rgb(t.bg_canvas))
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(6.0))
                                            .text_size(px(11.5))
                                            .text_color(rgb(t.text_secondary))
                                            .cursor_pointer()
                                            .hover(move |s| s.bg(rgb(t.bg_hover)))
                                            .on_click(cx.listener(|this, _ev: &ClickEvent, window, cx| {
                                                this.settings.custom_temp_dir.clear();
                                                this.settings_inputs.temp_dir.update(cx, |s, cx| {
                                                    s.set_value(String::new(), &mut *window, cx)
                                                });
                                                this.save_settings_with_toast(true, cx);
                                                this.refresh_settings_cache_stats();
                                            }))
                                            .child(
                                                Icon::new(IconName::RotateCw)
                                                    .xsmall()
                                                    .text_color(rgb(t.text_muted)),
                                            )
                                            .child("恢复系统默认"),
                                    ),
                            ),
                    )
                    // 卡片 2：远程图片磁盘缓存池
                    .child(
                        div()
                            .w_full()
                            .p(px(16.0))
                            .rounded(px(10.0))
                            .border_1()
                            .border_color(rgb(t.border_hairline))
                            .bg(rgb(t.bg_elevated))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(12.0))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(10.0))
                                    .child(
                                        div()
                                            .w(px(32.0))
                                            .h(px(32.0))
                                            .rounded(px(8.0))
                                            .bg(rgb(t.emerald_soft_bg))
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .child(
                                                Icon::new(IconName::HardDrive)
                                                    .small()
                                                    .text_color(rgb(t.emerald)),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_col()
                                            .gap(px(2.0))
                                            .child(
                                                div()
                                                    .text_size(px(12.5))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(rgb(t.text_primary))
                                                    .child("远程网络图片磁盘缓存池"),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(11.0))
                                                    .text_color(rgb(t.text_secondary))
                                                    .child(format!(
                                                        "已缓存 {} 个文件 · 共占用 {}",
                                                        cache_files,
                                                        image_engine::format_bytes(cache_bytes)
                                                    )),
                                            ),
                                    ),
                            )
                            .child(
                                div()
                                    .id("clear-remote-img-cache")
                                    .h(px(30.0))
                                    .px(px(12.0))
                                    .rounded(px(7.0))
                                    .border_1()
                                    .border_color(rgb(t.border_subtle))
                                    .bg(rgb(t.bg_canvas))
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(6.0))
                                    .text_size(px(11.5))
                                    .text_color(rgb(t.danger))
                                    .cursor_pointer()
                                    .hover(move |s| s.bg(rgb(t.danger_bg)))
                                    .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                                        let removed = image_engine::clear_remote_disk_cache();
                                        this.image_metas.clear();
                                        this.image_errors.clear();
                                        this.images.clear();
                                        this.refresh_settings_cache_stats();
                                        this.show_toast(
                                            format!("✓ 已清理 {removed} 个远程图片磁盘缓存文件"),
                                            false,
                                        );
                                        cx.notify();
                                    }))
                                    .child(Icon::new(IconName::Delete).xsmall().text_color(rgb(t.danger)))
                                    .child("清理磁盘缓存"),
                            ),
                    )
                    // 卡片 3：生效路径检视器
                    .child(
                        div()
                            .w_full()
                            .rounded(px(10.0))
                            .border_1()
                            .border_color(rgb(t.border_hairline))
                            .bg(rgb(t.bg_elevated))
                            .flex()
                            .flex_col()
                            .overflow_hidden()
                            .child(
                                div()
                                    .px(px(14.0))
                                    .py(px(9.0))
                                    .bg(rgb(t.bg_frame))
                                    .text_size(px(10.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(t.text_muted))
                                    .child("当前生效系统路径检视"),
                            )
                            .child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)))
                            .child(self.settings_path_row(
                                0,
                                "临时与缓存根目录",
                                effective,
                                t,
                                cx,
                            ))
                            .child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)))
                            .child(self.settings_path_row(
                                1,
                                "持久化配置文件 (settings.json)",
                                cfg_path,
                                t,
                                cx,
                            )),
                    )
                    .into_any_element()
            }

            // Tab 2：云端图床
            _ => {
                let viewed_provider = match self.settings_bed_tab {
                    0 => ImageBedProvider::Github,
                    1 => ImageBedProvider::TencentCos,
                    2 => ImageBedProvider::AliyunOss,
                    _ => ImageBedProvider::CustomWeb,
                };
                let viewed_is_active = self.settings.image_bed_provider == viewed_provider;

                let sub_tabs = [
                    (0u8, "GitHub 图床"),
                    (1u8, "腾讯云 COS"),
                    (2u8, "阿里云 OSS"),
                    (3u8, "自定义 Web"),
                ];
                let mut sub_track = div()
                    .p(px(2.5))
                    .rounded(px(7.0))
                    .bg(rgb(t.bg_canvas))
                    .border_1()
                    .border_color(rgb(t.border_hairline))
                    .flex()
                    .flex_row()
                    .gap(px(2.0));
                for (sid, slbl) in sub_tabs {
                    let active = self.settings_bed_tab == sid;
                    sub_track = sub_track.child(
                        div()
                            .id(("bed-subtab", sid as usize))
                            .px(px(10.0))
                            .py(px(4.0))
                            .rounded(px(5.0))
                            .bg(rgb(if active { t.accent } else { t.bg_canvas }))
                            .text_size(px(11.0))
                            .font_weight(if active {
                                FontWeight::SEMIBOLD
                            } else {
                                FontWeight::NORMAL
                            })
                            .text_color(rgb(if active {
                                0xFFFF_FFFF
                            } else {
                                t.text_secondary
                            }))
                            .cursor_pointer()
                            .hover(move |s| {
                                s.bg(rgb(if active { t.accent } else { t.bg_hover }))
                            })
                            .on_click(cx.listener(move |this, _ev: &ClickEvent, _window, cx| {
                                this.settings_bed_tab = sid;
                                this.settings_test_status = None;
                                this.settings_test_url = None;
                                cx.notify();
                            }))
                            .child(slbl),
                    );
                }

                let form_fields: AnyElement = match self.settings_bed_tab {
                    0 => div()
                        .w_full()
                        .flex()
                        .flex_col()
                        .gap(px(10.0))
                        .child(
                            div()
                                .w_full()
                                .flex()
                                .flex_row()
                                .gap(px(12.0))
                                .child(div().flex_1().min_w_0().child(self.settings_input_field(
                                    "仓库所有者 (Owner)",
                                    "例如 yijinglab",
                                    IconName::Github,
                                    &self.settings_inputs.gh_owner,
                                    false,
                                    t,
                                )))
                                .child(div().flex_1().min_w_0().child(self.settings_input_field(
                                    "仓库名称 (Repo)",
                                    "例如 picx-images",
                                    IconName::Folder,
                                    &self.settings_inputs.gh_repo,
                                    false,
                                    t,
                                ))),
                        )
                        .child(
                            div()
                                .w_full()
                                .flex()
                                .flex_row()
                                .gap(px(12.0))
                                .child(div().flex_1().min_w_0().child(self.settings_input_field(
                                    "目标分支 (Branch)",
                                    "默认 main",
                                    IconName::Settings2,
                                    &self.settings_inputs.gh_branch,
                                    false,
                                    t,
                                )))
                                .child(div().flex_1().min_w_0().child(self.settings_input_field(
                                    "存储路径前缀",
                                    "例如 images",
                                    IconName::FolderOpen,
                                    &self.settings_inputs.gh_prefix,
                                    false,
                                    t,
                                ))),
                        )
                        .child(self.settings_input_field(
                            "Personal Access Token",
                            "需要 repo 写权限 · 已加密隐藏",
                            IconName::Settings2,
                            &self.settings_inputs.gh_token,
                            true,
                            t,
                        ))
                        .child(self.settings_input_field(
                            "自定义加速域名（可选）",
                            "支持 {owner} {repo} {branch} {path} 模板",
                            IconName::Globe,
                            &self.settings_inputs.gh_domain,
                            false,
                            t,
                        ))
                        .into_any_element(),
                    1 => div()
                        .w_full()
                        .flex()
                        .flex_col()
                        .gap(px(10.0))
                        .child(
                            div()
                                .w_full()
                                .flex()
                                .flex_row()
                                .gap(px(12.0))
                                .child(div().flex_1().min_w_0().child(self.settings_input_field(
                                    "SecretId",
                                    "腾讯云 API 密钥 ID",
                                    IconName::Settings2,
                                    &self.settings_inputs.cos_secret_id,
                                    false,
                                    t,
                                )))
                                .child(div().flex_1().min_w_0().child(self.settings_input_field(
                                    "SecretKey",
                                    "已掩码保护",
                                    IconName::Settings2,
                                    &self.settings_inputs.cos_secret_key,
                                    true,
                                    t,
                                ))),
                        )
                        .child(
                            div()
                                .w_full()
                                .flex()
                                .flex_row()
                                .gap(px(12.0))
                                .child(div().flex_1().min_w_0().child(self.settings_input_field(
                                    "存储桶 Bucket（含 APPID）",
                                    "例如 icfh-imgs-1313391192",
                                    IconName::HardDrive,
                                    &self.settings_inputs.cos_bucket,
                                    false,
                                    t,
                                )))
                                .child(div().flex_1().min_w_0().child(self.settings_input_field(
                                    "所属地域 Region",
                                    "例如 ap-nanjing",
                                    IconName::Globe,
                                    &self.settings_inputs.cos_region,
                                    false,
                                    t,
                                ))),
                        )
                        .child(
                            div()
                                .w_full()
                                .flex()
                                .flex_row()
                                .gap(px(12.0))
                                .child(div().flex_1().min_w_0().child(self.settings_input_field(
                                    "存储路径前缀",
                                    "例如 images",
                                    IconName::Folder,
                                    &self.settings_inputs.cos_prefix,
                                    false,
                                    t,
                                )))
                                .child(div().flex_1().min_w_0().child(self.settings_input_field(
                                    "自定义加速域名（可选）",
                                    "留空使用默认 COS 外链",
                                    IconName::Network,
                                    &self.settings_inputs.cos_domain,
                                    false,
                                    t,
                                ))),
                        )
                        .child(self.settings_input_field(
                            "网址后缀（可选）",
                            "例如 ?imageMogr2/format/webp 或 !watermark，仅拼接到外链末尾",
                            IconName::ExternalLink,
                            &self.settings_inputs.cos_url_suffix,
                            false,
                            t,
                        ))
                        .into_any_element(),
                    2 => div()
                        .w_full()
                        .flex()
                        .flex_col()
                        .gap(px(10.0))
                        .child(
                            div()
                                .w_full()
                                .flex()
                                .flex_row()
                                .gap(px(12.0))
                                .child(div().flex_1().min_w_0().child(self.settings_input_field(
                                    "AccessKeyId",
                                    "阿里云 RAM / OSS AK",
                                    IconName::Settings2,
                                    &self.settings_inputs.oss_ak_id,
                                    false,
                                    t,
                                )))
                                .child(div().flex_1().min_w_0().child(self.settings_input_field(
                                    "AccessKeySecret",
                                    "已掩码保护",
                                    IconName::Settings2,
                                    &self.settings_inputs.oss_ak_secret,
                                    true,
                                    t,
                                ))),
                        )
                        .child(
                            div()
                                .w_full()
                                .flex()
                                .flex_row()
                                .gap(px(12.0))
                                .child(div().flex_1().min_w_0().child(self.settings_input_field(
                                    "存储桶 Bucket",
                                    "例如 my-blog-images",
                                    IconName::HardDrive,
                                    &self.settings_inputs.oss_bucket,
                                    false,
                                    t,
                                )))
                                .child(div().flex_1().min_w_0().child(self.settings_input_field(
                                    "地域节点 Endpoint",
                                    "oss-cn-hangzhou.aliyuncs.com",
                                    IconName::Globe,
                                    &self.settings_inputs.oss_endpoint,
                                    false,
                                    t,
                                ))),
                        )
                        .child(
                            div()
                                .w_full()
                                .flex()
                                .flex_row()
                                .gap(px(12.0))
                                .child(div().flex_1().min_w_0().child(self.settings_input_field(
                                    "存储路径前缀",
                                    "例如 images",
                                    IconName::Folder,
                                    &self.settings_inputs.oss_prefix,
                                    false,
                                    t,
                                )))
                                .child(div().flex_1().min_w_0().child(self.settings_input_field(
                                    "自定义加速域名（可选）",
                                    "留空使用默认 OSS 外链",
                                    IconName::Network,
                                    &self.settings_inputs.oss_domain,
                                    false,
                                    t,
                                ))),
                        )
                        .child(self.settings_input_field(
                            "网址后缀（可选）",
                            "例如 ?x-oss-process=image/format,webp 或 !watermark，仅拼接到外链末尾",
                            IconName::ExternalLink,
                            &self.settings_inputs.oss_url_suffix,
                            false,
                            t,
                        ))
                        .into_any_element(),
                    _ => div()
                        .w_full()
                        .flex()
                        .flex_col()
                        .gap(px(10.0))
                        .child(
                            div()
                                .w_full()
                                .flex()
                                .flex_row()
                                .gap(px(12.0))
                                .child(div().flex_1().min_w_0().child(self.settings_input_field(
                                    "API 地址",
                                    "必填 · POST 上传接口地址",
                                    IconName::Globe,
                                    &self.settings_inputs.web_api_url,
                                    false,
                                    t,
                                )))
                                .child(div().w(px(196.0)).flex_shrink_0().child(
                                    self.settings_input_field(
                                        "POST 参数名",
                                        "文件字段名，默认 file",
                                        IconName::FileText,
                                        &self.settings_inputs.web_post_param,
                                        false,
                                        t,
                                    ),
                                )),
                        )
                        .child(
                            div()
                                .pt(px(2.0))
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(8.0))
                                .child(
                                    div()
                                        .text_size(px(10.0))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(t.text_muted))
                                        .child("可选项 · 留空按标准 Multipart 上传并自动识别响应外链"),
                                )
                                .child(div().flex_1().h(px(1.0)).bg(rgb(t.border_hairline))),
                        )
                        .child(
                            div()
                                .w_full()
                                .flex()
                                .flex_row()
                                .gap(px(12.0))
                                .child(div().flex_1().min_w_0().child(self.settings_input_field(
                                    "JSON 路径（可选）",
                                    "如 data.links.url / image.url / 0.src",
                                    IconName::SquareTerminal,
                                    &self.settings_inputs.web_json_path,
                                    false,
                                    t,
                                )))
                                .child(div().flex_1().min_w_0().child(self.settings_input_field(
                                    "请求头（可选）",
                                    "JSON 对象或 Key: Value 分号分隔",
                                    IconName::Settings2,
                                    &self.settings_inputs.web_headers,
                                    false,
                                    t,
                                ))),
                        )
                        .child(self.settings_input_field(
                            "自定义请求体（可选）",
                            "JSON 附加表单字段（如 {\"strategy_id\": 1}），或含 {base64} / {filename} 模板",
                            IconName::FileText,
                            &self.settings_inputs.web_body,
                            false,
                            t,
                        ))
                        .into_any_element(),
                };

                let mut test_actions = div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .id("bed-test-upload")
                            .h(px(30.0))
                            .px(px(12.0))
                            .rounded(px(7.0))
                            .bg(rgb(t.accent_soft_bg))
                            .border_1()
                            .border_color(rgb(t.accent))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .text_size(px(11.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(t.accent_bar))
                            .cursor_pointer()
                            .hover(move |s| s.bg(rgb(t.bg_hover)))
                            .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                                this.test_current_image_bed(cx);
                            }))
                            .child(if self.settings_testing_bed {
                                "⏳ 正在测试上传…"
                            } else {
                                "⚡ 测试当前图床上传 (1×1 PNG)"
                            }),
                    );
                if let Some(ref test_url) = self.settings_test_url {
                    let copy_u = test_url.clone();
                    test_actions = test_actions.child(
                        div()
                            .id("bed-copy-test-url")
                            .h(px(30.0))
                            .px(px(10.0))
                            .rounded(px(7.0))
                            .bg(rgb(t.emerald_soft_bg))
                            .border_1()
                            .border_color(rgb(t.emerald))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(5.0))
                            .text_size(px(11.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(t.emerald))
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _ev: &ClickEvent, _window, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(copy_u.clone()));
                                this.show_toast("✓ 已复制测试上传链接", false);
                                cx.notify();
                            }))
                            .child(Icon::new(IconName::Copy).xsmall().text_color(rgb(t.emerald)))
                            .child("复制外链"),
                    );
                }

                let mut config_card = div()
                    .w_full()
                    .rounded(px(10.0))
                    .border_1()
                    .border_color(rgb(t.border_hairline))
                    .bg(rgb(t.bg_elevated))
                    .flex()
                    .flex_col()
                    .overflow_hidden()
                    .child(
                        div()
                            .px(px(14.0))
                            .py(px(10.0))
                            .bg(rgb(t.bg_frame))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(8.0))
                            .child(sub_track)
                            .child(if viewed_is_active {
                                div()
                                    .px(px(8.0))
                                    .py(px(3.0))
                                    .rounded(px(5.0))
                                    .bg(rgb(t.emerald_soft_bg))
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(4.0))
                                    .text_size(px(10.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(t.emerald))
                                    .child(
                                        Icon::new(IconName::CircleCheck)
                                            .xsmall()
                                            .text_color(rgb(t.emerald)),
                                    )
                                    .child("当前已启用")
                                    .into_any_element()
                            } else {
                                div()
                                    .id("bed-set-active-btn")
                                    .px(px(9.0))
                                    .py(px(3.5))
                                    .rounded(px(5.0))
                                    .border_1()
                                    .border_color(rgb(t.border_subtle))
                                    .bg(rgb(t.bg_elevated))
                                    .text_size(px(10.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(t.accent_bar))
                                    .cursor_pointer()
                                    .hover(move |s| s.bg(rgb(t.bg_hover)))
                                    .on_click(cx.listener(move |this, _ev: &ClickEvent, _window, cx| {
                                        this.settings.image_bed_provider = viewed_provider;
                                        this.save_settings_with_toast(true, cx);
                                    }))
                                    .child("设为生效图床")
                                    .into_any_element()
                            }),
                    )
                    .child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)))
                    .child(div().w_full().p(px(14.0)).child(form_fields))
                    .child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)))
                    .child(
                        div()
                            .px(px(14.0))
                            .py(px(10.0))
                            .bg(rgb(t.bg_frame))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(8.0))
                            .child(test_actions)
                            .child(
                                div()
                                    .text_size(px(10.0))
                                    .text_color(rgb(t.text_muted))
                                    .child("密钥仅保存在本机 settings.json"),
                            ),
                    );

                if let Some((ref msg, is_err)) = self.settings_test_status {
                    let status_icon = if is_err {
                        IconName::CircleAlert
                    } else {
                        IconName::CircleCheck
                    };
                    let status_fg = if is_err { t.danger } else { t.emerald };
                    config_card = config_card.child(
                        div()
                            .w_full()
                            .px(px(14.0))
                            .py(px(10.0))
                            .bg(rgb(if is_err {
                                t.danger_bg
                            } else {
                                t.emerald_soft_bg
                            }))
                            .flex()
                            .flex_row()
                            .items_start()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .pt(px(1.5))
                                    .child(Icon::new(status_icon).xsmall().text_color(rgb(status_fg))),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_size(px(11.0))
                                    .line_height(px(16.5))
                                    .text_color(rgb(status_fg))
                                    .child(StyledText::new(msg.clone())),
                            ),
                    );
                }

                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(px(14.0))
                    // 2×2 图床服务商选择网格
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .flex_col()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(t.text_secondary))
                                    .child("生效上传目标"),
                            )
                            .child(self.settings_provider_card(
                                0,
                                ImageBedProvider::Local,
                                IconName::HardDrive,
                                "Local Assets · 离线默认",
                                "纯本地离线模式，图片直接存入文档同级 assets 目录，零网络请求",
                                t,
                                cx,
                            ))
                            .child(
                                div()
                                    .w_full()
                                    .flex()
                                    .flex_row()
                                    .gap(px(10.0))
                                    .child(self.settings_provider_card(
                                        1,
                                        ImageBedProvider::Github,
                                        IconName::Github,
                                        "GitHub REST v3",
                                        "免服务器托管，原生支持 Raw 与 jsDelivr 加速",
                                        t,
                                        cx,
                                    ))
                                    .child(self.settings_provider_card(
                                        2,
                                        ImageBedProvider::TencentCos,
                                        IconName::Globe,
                                        "COS XML V5 签名",
                                        "直传腾讯云 COS，支持自定义域名与网址后缀",
                                        t,
                                        cx,
                                    )),
                            )
                            .child(
                                div()
                                    .w_full()
                                    .flex()
                                    .flex_row()
                                    .gap(px(10.0))
                                    .child(self.settings_provider_card(
                                        3,
                                        ImageBedProvider::AliyunOss,
                                        IconName::Network,
                                        "OSS V1 HMAC 签名",
                                        "直传阿里云 OSS / COS，支持自定义域名与网址后缀",
                                        t,
                                        cx,
                                    ))
                                    .child(self.settings_provider_card(
                                        4,
                                        ImageBedProvider::CustomWeb,
                                        IconName::SquareTerminal,
                                        "HTTP Multipart / JSON",
                                        "兼容兰空 LskyPro / Chevereto / EasyImages 与任意 API",
                                        t,
                                        cx,
                                    )),
                            ),
                    )
                    .child(config_card)
                    .into_any_element()
            }
        };

        let is_cloud_bed = self.settings.image_bed_provider != ImageBedProvider::Local;

        let mut header_right = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0));
        if self.settings_tab == 0 {
            header_right = header_right.child(
                div()
                    .id("reset-typography-btn")
                    .h(px(28.0))
                    .px(px(10.0))
                    .rounded(px(6.0))
                    .border_1()
                    .border_color(rgb(t.border_subtle))
                    .bg(rgb(t.bg_canvas))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(5.0))
                    .text_size(px(11.0))
                    .text_color(rgb(t.text_secondary))
                    .cursor_pointer()
                    .hover(move |s| s.bg(rgb(t.bg_hover)))
                    .on_click(cx.listener(|this, _ev: &ClickEvent, window, cx| {
                        this.settings.reset_typography();
                        this.settings_inputs.font_family.update(cx, |s, cx| {
                            s.set_value(String::new(), &mut *window, cx)
                        });
                        this.apply_typography_change(cx);
                        this.show_toast("✓ 已恢复默认排版参数", false);
                    }))
                    .child(Icon::new(IconName::RotateCw).xsmall().text_color(rgb(t.text_muted)))
                    .child("恢复默认排版"),
            );
        }
        header_right = header_right.child(
            div()
                .id("settings-close-x")
                .w(px(28.0))
                .h(px(28.0))
                .rounded(px(6.0))
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .hover(move |s| s.bg(rgb(t.bg_hover)))
                .on_click(cx.listener(|this, _ev: &ClickEvent, window, cx| {
                    this.close_settings(window, cx);
                }))
                .child(Icon::new(IconName::Close).small().text_color(rgb(t.text_muted))),
        );

        div()
            .id("settings-modal-backdrop")
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .bg(rgba(t.backdrop_rgba))
            .flex()
            .items_center()
            .justify_center()
            .p(px(24.0))
            .on_click(cx.listener(|this, _ev: &ClickEvent, window, cx| {
                this.close_settings(window, cx);
            }))
            .child(
                div()
                    .id("settings-modal-card")
                    .w(px(860.0))
                    .max_w_full()
                    .h(px(576.0))
                    .rounded(px(14.0))
                    .border_1()
                    .border_color(rgb(t.border_subtle))
                    .bg(rgb(t.bg_canvas))
                    .flex()
                    .flex_row()
                    .overflow_hidden()
                    .on_click(cx.listener(|_this, _ev: &ClickEvent, _window, cx| {
                        cx.stop_propagation();
                    }))
                    // 左侧导航栏（216px）
                    .child(
                        div()
                            .w(px(216.0))
                            .flex_shrink_0()
                            .h_full()
                            .bg(rgb(t.bg_sidebar))
                            .p(px(14.0))
                            .flex()
                            .flex_col()
                            .justify_between()
                            .child(
                                div()
                                    .w_full()
                                    .flex()
                                    .flex_col()
                                    .gap(px(6.0))
                                    // 品牌头
                                    .child(
                                        div()
                                            .px(px(6.0))
                                            .py(px(6.0))
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(10.0))
                                            .child(
                                                img(self.app_icon.clone())
                                                    .w(px(30.0))
                                                    .h(px(30.0))
                                                    .rounded(px(8.0)),
                                            )
                                            .child(
                                                div()
                                                    .flex()
                                                    .flex_col()
                                                    .gap(px(1.0))
                                                    .child(
                                                        div()
                                                            .text_size(px(13.5))
                                                            .font_weight(FontWeight::BOLD)
                                                            .text_color(rgb(t.text_primary))
                                                            .child("偏好设置"),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_size(px(10.0))
                                                            .text_color(rgb(t.text_muted))
                                                            .child(concat!("Velo-MD Studio · v", env!("CARGO_PKG_VERSION"))),
                                                    ),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .mt(px(4.0))
                                            .mb(px(6.0))
                                            .h(px(1.0))
                                            .w_full()
                                            .bg(rgb(t.border_hairline)),
                                    )
                                    .child(
                                        div()
                                            .px(px(8.0))
                                            .mb(px(2.0))
                                            .text_size(px(10.0))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(t.text_muted))
                                            .child("配置分类"),
                                    )
                                    .child(self.settings_nav_item(
                                        0,
                                        IconName::Palette,
                                        "外观与排版",
                                        "主题 · 字体 · 阅读韵律",
                                        t,
                                        cx,
                                    ))
                                    .child(self.settings_nav_item(
                                        1,
                                        IconName::HardDrive,
                                        "存储与缓存",
                                        "临时目录 · 磁盘缓存",
                                        t,
                                        cx,
                                    ))
                                    .child(self.settings_nav_item(
                                        2,
                                        IconName::Globe,
                                        "云端图床",
                                        "GitHub · COS · OSS · Web",
                                        t,
                                        cx,
                                    )),
                            )
                            // 左栏底部实时状态卡
                            .child(
                                div()
                                    .w_full()
                                    .p(px(10.0))
                                    .rounded(px(9.0))
                                    .border_1()
                                    .border_color(rgb(t.border_hairline))
                                    .bg(rgb(t.bg_elevated))
                                    .flex()
                                    .flex_col()
                                    .gap(px(6.0))
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .justify_between()
                                            .child(
                                                div()
                                                    .flex()
                                                    .flex_row()
                                                    .items_center()
                                                    .gap(px(5.0))
                                                    .child(
                                                        div()
                                                            .w(px(6.0))
                                                            .h(px(6.0))
                                                            .rounded(px(3.0))
                                                            .bg(rgb(if is_cloud_bed {
                                                                t.emerald
                                                            } else {
                                                                t.text_muted
                                                            })),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_size(px(10.0))
                                                            .text_color(rgb(t.text_muted))
                                                            .child("图床"),
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(10.5))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(rgb(if is_cloud_bed {
                                                        t.emerald
                                                    } else {
                                                        t.text_secondary
                                                    }))
                                                    .child(self.settings.image_bed_provider.label()),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .justify_between()
                                            .child(
                                                div()
                                                    .text_size(px(10.0))
                                                    .text_color(rgb(t.text_muted))
                                                    .child("排版"),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(10.0))
                                                    .text_color(rgb(t.text_secondary))
                                                    .child(format!(
                                                        "{:.1}px · {:.2}× · {:.0}px",
                                                        tm.font_size,
                                                        tm.line_height_scale,
                                                        tm.paragraph_gap
                                                    )),
                                            ),
                                    )
                                    .child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)))
                                    .child(
                                        div()
                                            .text_size(px(9.5))
                                            .text_color(rgb(t.text_muted))
                                            .child("快捷键 Ctrl+, 随时呼出"),
                                    ),
                            ),
                    )
                    .child(div().w(px(1.0)).h_full().bg(rgb(t.border_hairline)))
                    // 右侧主配置区
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .bg(rgb(t.bg_canvas))
                            .flex()
                            .flex_col()
                            // 右栏顶栏
                            .child(
                                div()
                                    .h(px(58.0))
                                    .flex_shrink_0()
                                    .px(px(22.0))
                                    .bg(rgb(t.bg_elevated))
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(12.0))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .flex()
                                            .flex_col()
                                            .gap(px(2.0))
                                            .child(
                                                div()
                                                    .text_size(px(14.5))
                                                    .font_weight(FontWeight::BOLD)
                                                    .text_color(rgb(t.text_primary))
                                                    .child(page_title),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(10.5))
                                                    .text_color(rgb(t.text_muted))
                                                    .child(page_desc),
                                            ),
                                    )
                                    .child(header_right),
                            )
                            .child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)))
                            // 右栏可滚动主体（Stateful id 必须在 overflow_y_scroll 之前）
                            .child(
                                div()
                                    .id("settings-modal-scroll")
                                    .flex_1()
                                    .min_h_0()
                                    .w_full()
                                    .overflow_y_scroll()
                                    .px(px(22.0))
                                    .py(px(18.0))
                                    .child(body_content),
                            )
                            .child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)))
                            // 右栏底栏
                            .child(
                                div()
                                    .h(px(50.0))
                                    .flex_shrink_0()
                                    .px(px(22.0))
                                    .bg(rgb(t.bg_elevated))
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(6.0))
                                            .child(
                                                Icon::new(IconName::CircleCheck)
                                                    .xsmall()
                                                    .text_color(rgb(t.emerald)),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(11.0))
                                                    .text_color(rgb(t.text_muted))
                                                    .child("所有修改实时生效并自动持久化至本机配置"),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(8.0))
                                            .child(
                                                div()
                                                    .id("settings-save-btn")
                                                    .h(px(30.0))
                                                    .px(px(13.0))
                                                    .rounded(px(7.0))
                                                    .border_1()
                                                    .border_color(rgb(t.border_subtle))
                                                    .bg(rgb(t.bg_canvas))
                                                    .flex()
                                                    .flex_row()
                                                    .items_center()
                                                    .gap(px(5.0))
                                                    .text_size(px(11.5))
                                                    .text_color(rgb(t.text_primary))
                                                    .cursor_pointer()
                                                    .hover(move |s| s.bg(rgb(t.bg_hover)))
                                                    .on_click(cx.listener(
                                                        |this, _ev: &ClickEvent, _window, cx| {
                                                            this.save_settings_with_toast(true, cx);
                                                            this.rebuild_all_heights();
                                                        },
                                                    ))
                                                    .child(
                                                        Icon::new(IconName::Check)
                                                            .xsmall()
                                                            .text_color(rgb(t.text_secondary)),
                                                    )
                                                    .child("保存配置"),
                                            )
                                            .child(
                                                div()
                                                    .id("settings-done-btn")
                                                    .h(px(30.0))
                                                    .px(px(16.0))
                                                    .rounded(px(7.0))
                                                    .bg(rgb(t.accent))
                                                    .flex()
                                                    .items_center()
                                                    .text_size(px(11.5))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(rgb(0xFFFF_FFFF))
                                                    .cursor_pointer()
                                                    .on_click(cx.listener(
                                                        |this, _ev: &ClickEvent, window, cx| {
                                                            this.close_settings(window, cx);
                                                        },
                                                    ))
                                                    .child("完成 (Esc)"),
                                            ),
                                    ),
                            ),
                    ),
            )
    }

    // ---------------------------------------------------------------- 状态栏

    fn statusbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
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
        let range = self
            .doc
            .blocks
            .get(focus_ix)
            .copied()
            .map(|b| {
                format!(
                    "Offset {}..{} ({}B)",
                    format_commas(b.start),
                    format_commas(b.end),
                    format_commas(b.len())
                )
            })
            .unwrap_or_else(|| "—".to_string());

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
                    .child(format!("撤销 {}", self.total_undo_depth(cx))),
            )
            .child(div().w(px(1.0)).h(px(11.0)).bg(rgb(t.border_subtle)))
            .child(
                div()
                    .text_size(px(10.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(rgb(if is_dirty {
                        t.amber
                    } else {
                        t.emerald
                    }))
                    .child(if is_dirty { "未保存" } else { "已保存" }),
            )
    }

    /// ```` ``` ```` 代码块语言自动补全浮层：顶层绝对定位、永不被虚拟列表裁剪，支持键盘 `↑`/`↓`/`Enter`/`Tab`/`Esc` 与鼠标点击。
    fn fence_completion_overlay(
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
            .borrow()
            .iter()
            .copied()
            .find(|r| r.ix == popup.block_ix)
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

        // 激活态编辑区实时按当前输入行数自适应撑高，防止多行源码或按 Enter 新增行被裁切。
        if let Some(ix) = self.active_block {
            if ix < self.doc.block_count() {
                let cur_h = self
                    .item_sizes
                    .get(ix)
                    .map(|s| s.height.as_f32())
                    .unwrap_or(0.0);
                let (desired_h, threshold) = if self.view_mode == ViewMode::Source {
                    let live_val = self.input.read(cx).value();
                    let (_, row_h) = self.source_editor_and_row_height(
                        ix,
                        live_val.as_ref(),
                        self.last_source_content_w,
                    );
                    (row_h, 0.5)
                } else {
                    let live_lines = self.input.read(cx).value().split('\n').count().max(1);
                    let base_h = self.base_heights.get(ix).copied().unwrap_or(38.0);
                    let disp_h = self.display_height_for(ix, base_h);
                    let card_h = ((live_lines as f32) * 21.0 + 124.0)
                        .clamp(172.0, 650.0)
                        .max(disp_h.min(650.0));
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
            if self.settings_open {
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

        if self.settings_open {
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

// ---------------------------------------------------------------- 纯辅助函数

/// 剥离剪贴板单行路径首尾成对引号与 `file://` 前缀（兼容 Windows `file:///C:/...` 与 macOS `file:///Users/...`）。
fn unquote_local_image_path(raw: &str) -> &str {
    let mut s = raw.trim();
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        s = &s[1..s.len() - 1];
    }
    if let Some(rest) = s.strip_prefix("file:///") {
        let bytes = rest.as_bytes();
        if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            return rest;
        }
        return &s["file://".len()..];
    }
    if let Some(rest) = s.strip_prefix("file://") {
        return rest;
    }
    s
}

fn pill_badge(label: &'static str, fg: u32, bg: u32) -> impl IntoElement {
    div()
        .px(px(7.0))
        .py(px(2.0))
        .rounded(px(4.0))
        .bg(rgb(bg))
        .text_size(px(10.0))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(rgb(fg))
        .child(label)
}

fn spec_kv(k: &'static str, v: String, value_color: u32, t: Theme) -> impl IntoElement {
    div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .text_size(px(10.5))
        .child(div().text_color(rgb(t.text_muted)).child(k))
        .child(
            div()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(rgb(value_color))
                .child(v),
        )
}

/// 将 `SpanStyle` 转为 `StyledText` 的局部 `HighlightStyle`。
fn span_highlight(style: SpanStyle, base_weight: FontWeight, t: Theme) -> Option<HighlightStyle> {
    match style {
        SpanStyle::Text | SpanStyle::Heading(_) | SpanStyle::Quote => None,
        SpanStyle::Bold => Some(HighlightStyle {
            font_weight: Some(FontWeight::BOLD),
            color: Some(rgb(t.text_primary).into()),
            ..Default::default()
        }),
        SpanStyle::Italic => Some(HighlightStyle {
            font_style: Some(FontStyle::Italic),
            color: Some(rgb(t.text_secondary).into()),
            ..Default::default()
        }),
        SpanStyle::BoldItalic => Some(HighlightStyle {
            font_weight: Some(FontWeight::BOLD),
            font_style: Some(FontStyle::Italic),
            color: Some(rgb(t.text_primary).into()),
            ..Default::default()
        }),
        SpanStyle::Strike => Some(HighlightStyle {
            color: Some(rgb(t.text_muted).into()),
            strikethrough: Some(StrikethroughStyle {
                thickness: px(1.0),
                color: Some(rgb(t.text_muted).into()),
            }),
            ..Default::default()
        }),
        SpanStyle::Link => Some(HighlightStyle {
            color: Some(rgb(t.accent_bar).into()),
            font_weight: Some(base_weight),
            underline: Some(UnderlineStyle {
                thickness: px(1.0),
                color: Some(rgb(t.accent_bar).into()),
                ..Default::default()
            }),
            ..Default::default()
        }),
        SpanStyle::Code | SpanStyle::CodeBlock => Some(HighlightStyle {
            color: Some(rgb(t.accent_bar).into()),
            background_color: Some(rgb(t.bg_code_inline).into()),
            ..Default::default()
        }),
        SpanStyle::Task(done) => Some(HighlightStyle {
            color: Some(rgb(if done { t.emerald } else { t.text_muted }).into()),
            ..Default::default()
        }),
    }
}

/// 用于含行内公式混排时的轻量文本 span（支持字符级选区高亮）。
fn render_inline_text_span(
    text: &str,
    style: SpanStyle,
    base_size: f32,
    base_weight: FontWeight,
    base_color: u32,
    local_sel: Option<Range<usize>>,
    t: Theme,
) -> AnyElement {
    let (size, weight, color, chip) = match style {
        SpanStyle::Bold => (base_size, FontWeight::BOLD, t.text_primary, false),
        SpanStyle::Italic => (base_size, base_weight, t.text_secondary, false),
        SpanStyle::BoldItalic => (base_size, FontWeight::BOLD, t.text_primary, false),
        SpanStyle::Strike => (base_size, base_weight, t.text_muted, false),
        SpanStyle::Link => (base_size, base_weight, t.accent_bar, false),
        SpanStyle::Code | SpanStyle::CodeBlock => {
            ((base_size - 1.5).max(11.0), FontWeight::NORMAL, t.accent_bar, true)
        }
        SpanStyle::Task(done) => (
            base_size,
            base_weight,
            if done { t.emerald } else { t.text_muted },
            false,
        ),
        SpanStyle::Text | SpanStyle::Heading(_) | SpanStyle::Quote => {
            (base_size, base_weight, base_color, false)
        }
    };

    let mut el = div()
        .text_size(px(size))
        .font_weight(weight)
        .text_color(rgb(color));
    if matches!(style, SpanStyle::Italic | SpanStyle::BoldItalic) {
        el = el.italic();
    }
    if matches!(style, SpanStyle::Strike) {
        el = el.line_through();
    }
    if chip {
        el = el
            .bg(rgb(t.bg_code_inline))
            .rounded(px(4.0))
            .px(px(4.0))
            .py(px(0.5));
    }
    if let Some(sel) = local_sel {
        let hl = merge_text_selection_highlight(text, Vec::new(), sel, t);
        if hl.is_empty() {
            el.child(text.to_owned()).into_any_element()
        } else {
            el.child(StyledText::new(text.to_owned()).with_highlights(hl))
                .into_any_element()
        }
    } else {
        el.child(text.to_owned()).into_any_element()
    }
}

/// 将含行内公式段落的长文本按字符边界切分为适合 `flex_wrap` 的短片段，避免不折行溢出。
fn split_wrap_chunks(text: &str, max_chars: usize) -> Vec<&str> {
    if text.chars().count() <= max_chars {
        return vec![text];
    }
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut count = 0usize;
    let mut last_space: Option<usize> = None;

    for (idx, ch) in text.char_indices() {
        if ch.is_whitespace() {
            last_space = Some(idx + ch.len_utf8());
        }
        count += 1;
        if count >= max_chars {
            let cut = last_space
                .filter(|&s| s > start)
                .unwrap_or(idx + ch.len_utf8());
            out.push(&text[start..cut]);
            start = cut;
            count = 0;
            last_space = None;
        }
    }
    if start < text.len() {
        out.push(&text[start..]);
    }
    out
}

/// 把 `image_engine` 产出的 BGRA8 解码缓冲封装为 GPUI `RenderImage`（不再二次 R/B 交换）。
fn to_image_view_entry(decoded: &DecodedImage) -> Option<ImageViewEntry> {
    let buffer =
        image::RgbaImage::from_raw(decoded.width, decoded.height, (*decoded.bgra).clone())?;
    let image = Arc::new(RenderImage::new([image::Frame::new(buffer)]));
    Some(ImageViewEntry {
        image,
        orig_w: decoded.orig_w,
        orig_h: decoded.orig_h,
        file_bytes: decoded.file_bytes,
        format_label: decoded.format_label,
        quality: decoded.quality,
        decode_ms: decoded.decode_ms,
    })
}

/// 判断粘贴文本是否为多段 / 结构化 Markdown（如多段落、标题、列表、表格、分割线、代码块或公式块），
/// 供流式模式空白激活块粘贴时自动提交并即时富文本渲染。
fn is_structured_multiline_markdown(s: &str) -> bool {
    let trimmed = s.trim();
    if !trimmed.contains('\n') {
        return false;
    }
    if trimmed.contains("\n\n") {
        return true;
    }
    let mut structural_lines = 0usize;
    for line in trimmed.lines() {
        let t = line.trim_start();
        if t.is_empty() {
            continue;
        }
        let is_struct = t.starts_with('#')
            || t.starts_with("- ")
            || t.starts_with("* ")
            || t.starts_with("+ ")
            || t.starts_with("> ")
            || t.starts_with('|')
            || t.starts_with("```")
            || t.starts_with("~~~")
            || t.starts_with("$$")
            || t == "---"
            || t == "***"
            || t == "___"
            || {
                let bytes = t.as_bytes();
                let mut k = 0usize;
                while k < bytes.len() && k < 6 && bytes[k].is_ascii_digit() {
                    k += 1;
                }
                k > 0 && bytes.get(k) == Some(&b'.') && bytes.get(k + 1) == Some(&b' ')
            };
        if is_struct {
            structural_lines += 1;
            if structural_lines >= 2 {
                return true;
            }
        }
    }
    false
}

/// 零延迟包装编译期预烘焙的 256×256 BGRA 品牌图标为 GPUI `RenderImage`（不再做 R/B 交换）。
fn load_app_icon() -> Arc<RenderImage> {
    debug_assert_eq!(APP_ICON_BGRA_256.len(), 256 * 256 * 4);
    let buffer = image::RgbaImage::from_raw(256, 256, APP_ICON_BGRA_256.to_vec())
        .expect("pre-baked 256x256 BGRA app icon must match buffer length");
    Arc::new(RenderImage::new([image::Frame::new(buffer)]))
}

/// 还原 256×256 RGBA 窗口图标，供 Linux X11 (`_NET_WM_ICON`) 在任务栏与 Alt+Tab 中展示品牌图标。
pub(crate) fn load_window_rgba_icon() -> Option<Arc<image::RgbaImage>> {
    let mut rgba = APP_ICON_BGRA_256.to_vec();
    for px in rgba.chunks_exact_mut(4) {
        px.swap(0, 2);
    }
    image::RgbaImage::from_raw(256, 256, rgba).map(Arc::new)
}

/// 把渲染好的 BGRA 位图包成 GPUI `RenderImage`，并按 2x 超采样换算自然逻辑像素尺寸。
///
/// GPUI 的纹理格式本身就是 BGRA；`RgbaImage` 在这里只当字节容器用，
/// **不要再做 R/B 交换**，否则会得到红蓝互换的「阿凡达蓝」。
fn to_formula_entry(
    formula: &RenderedFormula,
    scale_factor: f32,
    display: bool,
) -> Option<FormulaEntry> {
    let buffer =
        image::RgbaImage::from_raw(formula.width, formula.height, formula.bgra.clone())?;
    let image = Arc::new(RenderImage::new([image::Frame::new(buffer)]));
    let divisor = (scale_factor * 2.0).max(1.0);
    // 13.5pt Typst 字号 × 1.18 与 14.5px 正文视觉比例自然对齐。
    let scale_pt_to_px = if display { 1.24 } else { 1.12 };
    let mut lw = (formula.width as f32 / divisor) * scale_pt_to_px;
    let mut lh = (formula.height as f32 / divisor) * scale_pt_to_px;

    let max_w = if display { COLUMN_WIDTH - 56.0 } else { 420.0 };
    if lw > max_w && lw > 0.0 {
        let ratio = max_w / lw;
        lw *= ratio;
        lh *= ratio;
    }
    if !display && lh > 36.0 {
        let ratio = 36.0 / lh;
        lw *= ratio;
        lh *= ratio;
    }
    Some(FormulaEntry {
        image,
        logical_w: lw.max(8.0),
        logical_h: lh.max(12.0),
        pixel_w: formula.width,
        pixel_h: formula.height,
    })
}

/// 2x 放大灯箱的位图尺寸封装（放大展示并保证不超出 620×340 舞台）。
fn to_modal_formula_entry(formula: &RenderedFormula, modal_scale: f32) -> Option<FormulaEntry> {
    let buffer =
        image::RgbaImage::from_raw(formula.width, formula.height, formula.bgra.clone())?;
    let image = Arc::new(RenderImage::new([image::Frame::new(buffer)]));
    let divisor = (modal_scale * 2.0).max(1.0);
    let mut lw = (formula.width as f32 / divisor) * 2.15;
    let mut lh = (formula.height as f32 / divisor) * 2.15;
    if lw > 610.0 {
        let r = 610.0 / lw;
        lw *= r;
        lh *= r;
    }
    if lh > 320.0 {
        let r = 320.0 / lh;
        lw *= r;
        lh *= r;
    }
    Some(FormulaEntry {
        image,
        logical_w: lw.max(24.0),
        logical_h: lh.max(24.0),
        pixel_w: formula.width,
        pixel_h: formula.height,
    })
}

/// 提取文本中第一条 `$$...$$`、`\[...\]`、` ```math `、`\( ... \)` 或 `$...$` 公式源码（供双击公式块与缓存测速用）。
fn first_latex_in_text(text: &str) -> Option<String> {
    if let Some(start) = text.find("$$") {
        let after = &text[start + 2..];
        if let Some(end) = after.find("$$") {
            let body = after[..end].trim();
            if !body.is_empty() {
                return Some(body.to_owned());
            }
        }
    }
    if let Some(start) = text.find("\\[") {
        let after = &text[start + 2..];
        if let Some(end) = after.find("\\]") {
            let body = after[..end].trim();
            if !body.is_empty() {
                return Some(body.to_owned());
            }
        }
    }
    let trimmed = text.trim();
    if let Some(first_nl) = trimmed.find('\n') {
        let head = trimmed[..first_nl].trim();
        let fence_lang = head
            .strip_prefix("```")
            .or_else(|| head.strip_prefix("~~~"))
            .map(|s| s.split_whitespace().next().unwrap_or(""));
        if let Some(lang) = fence_lang {
            if lang.eq_ignore_ascii_case("math") || lang.eq_ignore_ascii_case("katex") {
                let inner = strip_trailing_closing_fence(&trimmed[first_nl + 1..]);
                let body = inner.trim();
                if !body.is_empty() {
                    return Some(body.to_owned());
                }
            }
        }
    }
    if let Some(start) = text.find("\\(") {
        let after = &text[start + 2..];
        if let Some(end) = after.find("\\)") {
            let body = after[..end].trim();
            if !body.is_empty() && !body.contains('\n') {
                return Some(body.to_owned());
            }
        }
    }
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'$' {
            let rest = &text[i + 1..];
            if let Some(end) = rest.find('$') {
                let body = rest[..end].trim();
                if !body.is_empty() && !body.contains('\n') {
                    return Some(body.to_owned());
                }
            }
            break;
        }
        i += 1;
    }
    None
}

/// 判断块文本首行（忽略前导空格/制表符）是否以围栏代码块起始标记开头。
fn starts_with_fence_marker(text: &str) -> bool {
    let trimmed = text.trim_start_matches([' ', '\t']);
    trimmed.starts_with("```") || trimmed.starts_with("~~~")
}

/// 剥离超长围栏代码块末尾续块上的结束围栏行（如 ```` ``` ```` 或 `~~~`），保留真实代码内容。
fn strip_trailing_closing_fence(text: &str) -> String {
    let body = text.trim_end_matches(['\n', '\r']);
    let mut lines: Vec<&str> = body.lines().collect();
    if let Some(last) = lines.last() {
        let trimmed = last.trim();
        let is_backtick_fence =
            trimmed.len() >= 3 && trimmed.bytes().all(|b| b == b'`');
        let is_tilde_fence =
            trimmed.len() >= 3 && trimmed.bytes().all(|b| b == b'~');
        if is_backtick_fence || is_tilde_fence {
            lines.pop();
        }
    }
    lines.join("\n")
}

/// 千分位格式化（用于大文档块号与字节数展示）。
fn format_commas(n: usize) -> String {
    if n == 0 {
        return "0".to_owned();
    }
    let mut digits = Vec::with_capacity(20);
    let mut v = n;
    while v > 0 {
        digits.push(b'0' + (v % 10) as u8);
        v /= 10;
    }
    digits.reverse();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, d) in digits.iter().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(*d as char);
    }
    out
}

/// 按字符数截断，避免把 CJK 或 Emoji 切坏。
fn truncate(text: &str, max_chars: usize) -> String {
    let mut out = String::with_capacity(max_chars * 3);
    for (i, ch) in text.chars().enumerate() {
        if i >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

// ---------------------------------------------------------------- 纯 GPUI 单色几何工具栏图标

fn icon_pencil(color: u32) -> AnyElement {
    div()
        .text_size(px(13.0))
        .text_color(rgb(color))
        .child("✎")
        .into_any_element()
}

fn icon_split_pane(color: u32) -> AnyElement {
    div()
        .w(px(14.0))
        .h(px(12.0))
        .rounded(px(2.0))
        .border_1()
        .border_color(rgb(color))
        .flex()
        .items_center()
        .justify_center()
        .child(div().w(px(1.0)).h_full().bg(rgb(color)))
        .into_any_element()
}

fn icon_save_disk(color: u32, dirty: bool, dot_color: u32) -> AnyElement {
    let disk = div()
        .w(px(13.0))
        .h(px(13.0))
        .rounded(px(2.0))
        .border_1()
        .border_color(rgb(color))
        .flex()
        .flex_col()
        .items_center()
        .justify_between()
        .py(px(1.0))
        .child(
            div()
                .w(px(7.0))
                .h(px(3.5))
                .border_1()
                .border_color(rgb(color)),
        )
        .child(
            div()
                .w(px(8.0))
                .h(px(4.0))
                .border_1()
                .border_color(rgb(color)),
        );
    if dirty {
        div()
            .flex()
            .flex_row()
            .items_start()
            .gap(px(1.0))
            .child(disk)
            .child(div().w(px(4.5)).h(px(4.5)).rounded(px(2.5)).bg(rgb(dot_color)))
            .into_any_element()
    } else {
        disk.into_any_element()
    }
}

fn icon_printer(color: u32) -> AnyElement {
    div()
        .w(px(14.0))
        .h(px(14.0))
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .child(
            div()
                .w(px(8.0))
                .h(px(3.5))
                .border_1()
                .border_color(rgb(color)),
        )
        .child(
            div()
                .w(px(14.0))
                .h(px(6.0))
                .rounded(px(1.5))
                .border_1()
                .border_color(rgb(color)),
        )
        .child(
            div()
                .w(px(8.0))
                .h(px(4.0))
                .border_1()
                .border_color(rgb(color)),
        )
        .into_any_element()
}

fn icon_strike_s(color: u32) -> AnyElement {
    div()
        .relative()
        .w(px(14.0))
        .h(px(16.0))
        .flex()
        .items_center()
        .justify_center()
        .child(
            div()
                .text_size(px(13.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(rgb(color))
                .child("S"),
        )
        .child(
            div()
                .absolute()
                .w(px(12.0))
                .h(px(1.5))
                .bg(rgb(color)),
        )
        .into_any_element()
}

fn icon_bullet_list(color: u32) -> AnyElement {
    let row = || {
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(2.5))
            .child(div().w(px(2.5)).h(px(2.5)).rounded(px(1.5)).bg(rgb(color)))
            .child(div().w(px(9.0)).h(px(1.5)).rounded(px(0.5)).bg(rgb(color)))
    };
    div()
        .w(px(14.0))
        .h(px(12.0))
        .flex()
        .flex_col()
        .justify_between()
        .child(row())
        .child(row())
        .child(row())
        .into_any_element()
}

fn icon_ordered_list(color: u32) -> AnyElement {
    let row = |num: &'static str| {
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(2.0))
            .child(
                div()
                    .w(px(5.0))
                    .text_size(px(7.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(color))
                    .child(num),
            )
            .child(div().w(px(8.0)).h(px(1.5)).rounded(px(0.5)).bg(rgb(color)))
    };
    div()
        .w(px(15.0))
        .h(px(13.0))
        .flex()
        .flex_col()
        .justify_between()
        .child(row("1"))
        .child(row("2"))
        .into_any_element()
}

fn icon_task_box(color: u32) -> AnyElement {
    div()
        .w(px(13.0))
        .h(px(13.0))
        .rounded(px(2.5))
        .border_1()
        .border_color(rgb(color))
        .flex()
        .items_center()
        .justify_center()
        .text_size(px(9.5))
        .font_weight(FontWeight::BOLD)
        .text_color(rgb(color))
        .child("✓")
        .into_any_element()
}

fn icon_link_chain(color: u32) -> AnyElement {
    div()
        .flex()
        .flex_row()
        .items_center()
        .child(
            div()
                .w(px(7.5))
                .h(px(5.0))
                .rounded(px(2.5))
                .border_1()
                .border_color(rgb(color)),
        )
        .child(div().w(px(3.0)).h(px(1.5)).bg(rgb(color)))
        .child(
            div()
                .w(px(7.5))
                .h(px(5.0))
                .rounded(px(2.5))
                .border_1()
                .border_color(rgb(color)),
        )
        .into_any_element()
}

fn icon_table_grid(color: u32) -> AnyElement {
    div()
        .w(px(14.0))
        .h(px(12.0))
        .rounded(px(2.0))
        .border_1()
        .border_color(rgb(color))
        .flex()
        .flex_col()
        .child(div().h(px(3.5)).w_full().bg(rgb(color)))
        .child(
            div()
                .flex_1()
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .justify_center()
                .child(div().w(px(1.0)).h_full().bg(rgb(color))),
        )
        .into_any_element()
}

fn icon_hrule(color: u32) -> AnyElement {
    div()
        .w(px(14.0))
        .h(px(2.0))
        .rounded(px(1.0))
        .bg(rgb(color))
        .into_any_element()
}

fn icon_settings_sliders(color: u32) -> AnyElement {
    let row = |knob_left: f32| {
        div()
            .relative()
            .w(px(14.0))
            .h(px(4.0))
            .flex()
            .items_center()
            .child(div().w_full().h(px(1.5)).rounded(px(0.75)).bg(rgb(color)))
            .child(
                div()
                    .absolute()
                    .left(px(knob_left))
                    .w(px(3.5))
                    .h(px(3.5))
                    .rounded(px(2.0))
                    .bg(rgb(color)),
            )
    };
    div()
        .w(px(14.0))
        .h(px(13.0))
        .flex()
        .flex_col()
        .justify_between()
        .child(row(2.5))
        .child(row(8.5))
        .child(row(4.5))
        .into_any_element()
}

fn gpui_font_weight(weight: u16) -> FontWeight {
    match settings::normalize_font_weight(weight) {
        300 => FontWeight::LIGHT,
        500 => FontWeight::MEDIUM,
        600 => FontWeight::SEMIBOLD,
        700 => FontWeight::BOLD,
        _ => FontWeight::NORMAL,
    }
}

fn text_may_contain_heading(s: &str) -> bool {
    s.contains('#') || s.contains("===") || s.contains("---")
}

fn make_setting_input(
    initial: &str,
    placeholder: &'static str,
    is_secret: bool,
    window: &mut Window,
    cx: &mut Context<EditorView>,
) -> Entity<InputState> {
    let init = initial.to_owned();
    let entity = cx.new(|cx| {
        let mut state = InputState::new(&mut *window, cx).placeholder(placeholder);
        if is_secret {
            state = state.masked(true);
        }
        state
    });
    if !init.is_empty() {
        entity.update(cx, |s, cx| s.set_value(init, &mut *window, cx));
    }
    entity
}

fn build_settings_inputs(
    s: &AppSettings,
    window: &mut Window,
    cx: &mut Context<EditorView>,
) -> SettingsInputs {
    SettingsInputs {
        font_family: make_setting_input(
            &s.font_family,
            "留空为系统默认字体，例如 Microsoft YaHei / LXGW WenKai",
            false,
            window,
            cx,
        ),
        temp_dir: make_setting_input(
            &s.custom_temp_dir,
            "留空使用操作系统默认临时目录",
            false,
            window,
            cx,
        ),
        gh_owner: make_setting_input(&s.github.owner, "GitHub 用户名或组织名", false, window, cx),
        gh_repo: make_setting_input(&s.github.repo, "图床仓库名", false, window, cx),
        gh_branch: make_setting_input(&s.github.branch, "main", false, window, cx),
        gh_token: make_setting_input(
            &s.github.token,
            "ghp_... 或 github_pat_...",
            true,
            window,
            cx,
        ),
        gh_prefix: make_setting_input(&s.github.path_prefix, "images", false, window, cx),
        gh_domain: make_setting_input(
            &s.github.custom_domain,
            "可选，如 https://cdn.jsdelivr.net/gh/{owner}/{repo}@{branch}/{path}",
            false,
            window,
            cx,
        ),
        cos_secret_id: make_setting_input(
            &s.tencent_cos.secret_id,
            "AKID...",
            false,
            window,
            cx,
        ),
        cos_secret_key: make_setting_input(
            &s.tencent_cos.secret_key,
            "SecretKey",
            true,
            window,
            cx,
        ),
        cos_bucket: make_setting_input(
            &s.tencent_cos.bucket,
            "examplebucket-1250000000",
            false,
            window,
            cx,
        ),
        cos_region: make_setting_input(&s.tencent_cos.region, "ap-nanjing", false, window, cx),
        cos_prefix: make_setting_input(&s.tencent_cos.path_prefix, "images", false, window, cx),
        cos_domain: make_setting_input(
            &s.tencent_cos.custom_domain,
            "可选自定义域名",
            false,
            window,
            cx,
        ),
        cos_url_suffix: make_setting_input(
            &s.tencent_cos.url_suffix,
            "可选，如 ?imageMogr2/format/webp 或 !watermark",
            false,
            window,
            cx,
        ),
        oss_ak_id: make_setting_input(
            &s.aliyun_oss.access_key_id,
            "LTAI...",
            false,
            window,
            cx,
        ),
        oss_ak_secret: make_setting_input(
            &s.aliyun_oss.access_key_secret,
            "AccessKeySecret",
            true,
            window,
            cx,
        ),
        oss_bucket: make_setting_input(&s.aliyun_oss.bucket, "my-bucket", false, window, cx),
        oss_endpoint: make_setting_input(
            &s.aliyun_oss.endpoint,
            "oss-cn-hangzhou.aliyuncs.com",
            false,
            window,
            cx,
        ),
        oss_prefix: make_setting_input(&s.aliyun_oss.path_prefix, "images", false, window, cx),
        oss_domain: make_setting_input(
            &s.aliyun_oss.custom_domain,
            "可选自定义域名",
            false,
            window,
            cx,
        ),
        oss_url_suffix: make_setting_input(
            &s.aliyun_oss.url_suffix,
            "可选，如 ?x-oss-process=image/format,webp 或 !watermark",
            false,
            window,
            cx,
        ),
        web_api_url: make_setting_input(
            &s.custom_web.api_url,
            "https://img.example.com/api/v1/upload",
            false,
            window,
            cx,
        ),
        web_post_param: make_setting_input(
            &s.custom_web.post_param,
            "file",
            false,
            window,
            cx,
        ),
        web_json_path: make_setting_input(
            &s.custom_web.json_path,
            "留空自动识别，如 data.links.url / 0.src",
            false,
            window,
            cx,
        ),
        web_headers: make_setting_input(
            &s.custom_web.custom_headers,
            "可选，如 {\"Authorization\": \"Bearer xxx\"}",
            false,
            window,
            cx,
        ),
        web_body: make_setting_input(
            &s.custom_web.custom_body,
            "可选，如 {\"strategy_id\": 1} 或 {\"image\": \"{base64}\"}",
            false,
            window,
            cx,
        ),
    }
}

fn set_input_if_diff(
    ent: &Entity<InputState>,
    val: &str,
    window: &mut Window,
    cx: &mut Context<EditorView>,
) {
    if ent.read(cx).value().to_string() != val {
        let owned = val.to_owned();
        ent.update(cx, |st, cx| st.set_value(owned, &mut *window, cx));
    }
}

fn sync_inputs_from_settings(
    inputs: &SettingsInputs,
    s: &AppSettings,
    window: &mut Window,
    cx: &mut Context<EditorView>,
) {
    set_input_if_diff(&inputs.font_family, &s.font_family, window, cx);
    set_input_if_diff(&inputs.temp_dir, &s.custom_temp_dir, window, cx);
    set_input_if_diff(&inputs.gh_owner, &s.github.owner, window, cx);
    set_input_if_diff(&inputs.gh_repo, &s.github.repo, window, cx);
    set_input_if_diff(&inputs.gh_branch, &s.github.branch, window, cx);
    set_input_if_diff(&inputs.gh_token, &s.github.token, window, cx);
    set_input_if_diff(&inputs.gh_prefix, &s.github.path_prefix, window, cx);
    set_input_if_diff(&inputs.gh_domain, &s.github.custom_domain, window, cx);
    set_input_if_diff(&inputs.cos_secret_id, &s.tencent_cos.secret_id, window, cx);
    set_input_if_diff(&inputs.cos_secret_key, &s.tencent_cos.secret_key, window, cx);
    set_input_if_diff(&inputs.cos_bucket, &s.tencent_cos.bucket, window, cx);
    set_input_if_diff(&inputs.cos_region, &s.tencent_cos.region, window, cx);
    set_input_if_diff(&inputs.cos_prefix, &s.tencent_cos.path_prefix, window, cx);
    set_input_if_diff(&inputs.cos_domain, &s.tencent_cos.custom_domain, window, cx);
    set_input_if_diff(&inputs.cos_url_suffix, &s.tencent_cos.url_suffix, window, cx);
    set_input_if_diff(&inputs.oss_ak_id, &s.aliyun_oss.access_key_id, window, cx);
    set_input_if_diff(
        &inputs.oss_ak_secret,
        &s.aliyun_oss.access_key_secret,
        window,
        cx,
    );
    set_input_if_diff(&inputs.oss_bucket, &s.aliyun_oss.bucket, window, cx);
    set_input_if_diff(&inputs.oss_endpoint, &s.aliyun_oss.endpoint, window, cx);
    set_input_if_diff(&inputs.oss_prefix, &s.aliyun_oss.path_prefix, window, cx);
    set_input_if_diff(&inputs.oss_domain, &s.aliyun_oss.custom_domain, window, cx);
    set_input_if_diff(&inputs.oss_url_suffix, &s.aliyun_oss.url_suffix, window, cx);
    set_input_if_diff(&inputs.web_api_url, &s.custom_web.api_url, window, cx);
    set_input_if_diff(&inputs.web_post_param, &s.custom_web.post_param, window, cx);
    set_input_if_diff(&inputs.web_json_path, &s.custom_web.json_path, window, cx);
    set_input_if_diff(&inputs.web_headers, &s.custom_web.custom_headers, window, cx);
    set_input_if_diff(&inputs.web_body, &s.custom_web.custom_body, window, cx);
}

fn sync_single_line_input(
    entity: &Entity<InputState>,
    target: &mut String,
    window: &mut Window,
    cx: &mut Context<EditorView>,
) -> bool {
    let raw = entity.read(cx).value().to_string();
    let cleaned = if raw.contains('\n') || raw.contains('\r') {
        let c = raw.replace(['\n', '\r'], "");
        entity.update(cx, |s, cx| s.set_value(c.clone(), &mut *window, cx));
        c
    } else {
        raw
    };
    if *target != cleaned {
        *target = cleaned;
        true
    } else {
        false
    }
}

/// 0×0 零干扰坐标探针：每帧将行窗格在窗口坐标系中的真实左上角 `(x, y)` 写入共享表，
/// 供全模式鼠标拖拽选区精准反查指针命中的块与字符偏移。
fn row_bounds_probe(
    store: Rc<RefCell<Vec<RowHitBox>>>,
    ix: usize,
    source_pane: bool,
    row_w: f32,
    row_h: f32,
) -> impl IntoElement {
    div()
        .absolute()
        .top_0()
        .left_0()
        .w(px(0.0))
        .h(px(0.0))
        .child(gpui_kit::canvas(
            |_, _, _| (),
            move |bounds, (), _, _| {
                let entry = RowHitBox {
                    ix,
                    source_pane,
                    x: bounds.origin.x.as_f32(),
                    y: bounds.origin.y.as_f32(),
                    w: row_w,
                    h: row_h,
                };
                let mut list = store.borrow_mut();
                if let Some(slot) = list
                    .iter_mut()
                    .find(|r| r.ix == ix && r.source_pane == source_pane)
                {
                    *slot = entry;
                } else {
                    list.push(entry);
                }
            },
        ))
}

/// 实时识别激活编辑块的 Markdown 格式标签，供编辑卡片右上角展示。
fn detect_block_format_label(raw: &str) -> &'static str {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "空白段落";
    }
    let parsed = markdown::parse_rich_block(trimmed);
    match parsed.nodes.first() {
        Some(RichNode::Heading { level, .. }) => match *level {
            1 => "H1 标题",
            2 => "H2 标题",
            3 => "H3 标题",
            4 => "H4 标题",
            5 => "H5 标题",
            _ => "H6 标题",
        },
        Some(RichNode::Table { .. }) => "表格",
        Some(RichNode::CodeBlock { .. }) => "代码块",
        Some(RichNode::DisplayMath { .. }) => "公式块",
        Some(RichNode::Quote { .. }) => "引用块",
        Some(RichNode::Image { .. }) => "图片",
        Some(RichNode::Rule) => "分割线",
        Some(RichNode::List { items }) => {
            if items
                .iter()
                .any(|it| matches!(it.marker, ListMarker::Task { .. }))
            {
                "任务列表"
            } else if items
                .first()
                .is_some_and(|it| matches!(it.marker, ListMarker::Ordered(_)))
            {
                "有序列表"
            } else {
                "无序列表"
            }
        }
        Some(RichNode::Paragraph { content }) => {
            if content.iter().any(|c| matches!(c, InlineItem::Math { .. })) {
                "含公式段落"
            } else if content.iter().any(|c| matches!(c, InlineItem::Image { .. })) {
                "图文段落"
            } else {
                "正文段落"
            }
        }
        None => "正文段落",
    }
}

fn format_compact_bytes(bytes: usize) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    }
}

/// 将行内元素序列化为纯文本流，与 `render_inline_items` 消费的 `preview_text_cursor` 逐字节一致。
fn append_inline_items_stream(out: &mut String, items: &[InlineItem]) {
    for item in items {
        match item {
            InlineItem::Text { text, .. } => out.push_str(text),
            InlineItem::Math { latex, display } => {
                if *display {
                    out.push_str("$$");
                    out.push_str(latex);
                    out.push_str("$$");
                } else {
                    out.push('$');
                    out.push_str(latex);
                    out.push('$');
                }
            }
            InlineItem::Image { alt, src, .. } => {
                out.push_str("![");
                out.push_str(alt);
                out.push_str("](");
                out.push_str(src);
                out.push(')');
            }
        }
    }
}

/// 将已解析的 `RichBlock` 序列化为渲染态纯文本流（节点间 `\n`、表格列间 `\t`），
/// 确保 `render_preview_block` 的选区高亮游标与剪贴板复制内容 100% 逐字节对齐。
fn collect_rich_block_plain_text(block: &RichBlock) -> String {
    let mut out = String::new();
    for (ni, node) in block.nodes.iter().enumerate() {
        if ni > 0 {
            out.push('\n');
        }
        match node {
            RichNode::Heading { content, .. } | RichNode::Paragraph { content } => {
                append_inline_items_stream(&mut out, content);
            }
            RichNode::Quote { lines } => {
                for (li, line) in lines.iter().enumerate() {
                    if li > 0 {
                        out.push('\n');
                    }
                    append_inline_items_stream(&mut out, line);
                }
            }
            RichNode::List { items } => {
                for (li, item) in items.iter().enumerate() {
                    if li > 0 {
                        out.push('\n');
                    }
                    append_inline_items_stream(&mut out, &item.content);
                }
            }
            RichNode::CodeBlock { code, .. } => {
                out.push_str(code);
            }
            RichNode::DisplayMath { latex } => {
                out.push_str("$$\n");
                out.push_str(latex);
                out.push_str("\n$$");
            }
            RichNode::Image { alt, src, .. } => {
                out.push_str("![");
                out.push_str(alt);
                out.push_str("](");
                out.push_str(src);
                out.push(')');
            }
            RichNode::Table { headers, rows } => {
                let col_count = headers
                    .len()
                    .max(rows.iter().map(|r| r.len()).max().unwrap_or(0))
                    .max(1);
                let mut wrote_row = false;
                if !headers.is_empty() {
                    for ci in 0..col_count {
                        if ci > 0 {
                            out.push('\t');
                        }
                        if let Some(cell) = headers.get(ci) {
                            append_inline_items_stream(&mut out, cell);
                        }
                    }
                    wrote_row = true;
                }
                for row in rows {
                    if wrote_row {
                        out.push('\n');
                    }
                    for ci in 0..col_count {
                        if ci > 0 {
                            out.push('\t');
                        }
                        if let Some(cell) = row.get(ci) {
                            append_inline_items_stream(&mut out, cell);
                        }
                    }
                    wrote_row = true;
                }
            }
            RichNode::Rule => {
                out.push_str("---");
            }
        }
    }
    out
}

fn escape_gfm_cell(s: &str) -> String {
    s.replace('|', "\\|").replace(['\r', '\n'], " ")
}

fn reconstruct_gfm_table_markdown(
    headers: &[Vec<InlineItem>],
    rows: &[Vec<Vec<InlineItem>>],
) -> String {
    let col_count = headers
        .len()
        .max(rows.iter().map(|r| r.len()).max().unwrap_or(0))
        .max(1);
    let mut lines = Vec::with_capacity(rows.len() + 2);
    let format_row = |cells: &[Vec<InlineItem>]| -> String {
        let mut line = String::from("|");
        for ci in 0..col_count {
            let mut raw_cell = String::new();
            if let Some(items) = cells.get(ci) {
                append_inline_items_stream(&mut raw_cell, items);
            }
            line.push(' ');
            line.push_str(&escape_gfm_cell(raw_cell.trim()));
            line.push_str(" |");
        }
        line
    };

    if !headers.is_empty() {
        lines.push(format_row(headers));
        let mut sep = String::from("|");
        for _ in 0..col_count {
            sep.push_str(" --- |");
        }
        lines.push(sep);
    }
    for row in rows {
        lines.push(format_row(row));
    }
    lines.join("\n")
}

/// 优先保留纯表格块的原始 Markdown（含对齐符号与行内标记），混合块则回退为规范 GFM 表格重建。
fn table_markdown_for_copy(
    raw_block: &str,
    headers: &[Vec<InlineItem>],
    rows: &[Vec<Vec<InlineItem>>],
) -> String {
    let trimmed = raw_block.trim();
    if !trimmed.is_empty() {
        let non_empty: Vec<&str> = trimmed
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect();
        if !non_empty.is_empty() && non_empty.iter().all(|l| l.contains('|')) {
            return trimmed.to_owned();
        }
    }
    reconstruct_gfm_table_markdown(headers, rows)
}

fn selection_highlight_bg(t: Theme) -> u32 {
    if t.bg_canvas < 0x404040 {
        0x2F3B6E
    } else {
        0xC7D2FE
    }
}

/// 将选区区间 `sel` 合并进已有的 `HighlightStyle` 列表，输出严格递增、互不重叠、
/// 且端点全部落在合法 UTF-8 字符边界的高亮区间，供 `StyledText::with_highlights` 安全渲染。
fn merge_text_selection_highlight(
    text: &str,
    existing: Vec<(Range<usize>, HighlightStyle)>,
    sel: Range<usize>,
    t: Theme,
) -> Vec<(Range<usize>, HighlightStyle)> {
    let len = text.len();
    let s = formatting::clamp_char_boundary(text, sel.start.min(len));
    let e = formatting::clamp_char_boundary(text, sel.end.min(len));
    if s >= e {
        return existing;
    }
    let sel_bg_hex = selection_highlight_bg(t);
    let base_sel_style = HighlightStyle {
        background_color: Some(rgb(sel_bg_hex).into()),
        ..Default::default()
    };

    let mut points = Vec::with_capacity(existing.len() * 2 + 2);
    points.push(s);
    points.push(e);
    for (r, _) in &existing {
        let rs = formatting::clamp_char_boundary(text, r.start.min(len));
        let re = formatting::clamp_char_boundary(text, r.end.min(len));
        if rs < re {
            points.push(rs);
            points.push(re);
        }
    }
    points.sort_unstable();
    points.dedup();

    let mut out: Vec<(Range<usize>, HighlightStyle)> = Vec::with_capacity(points.len());
    for pair in points.windows(2) {
        let a = pair[0];
        let b = pair[1];
        if a >= b {
            continue;
        }
        let in_sel = a >= s && b <= e;
        let orig = existing
            .iter()
            .find(|(r, _)| r.start <= a && r.end >= b)
            .map(|(_, st)| st.clone());
        match (orig, in_sel) {
            (Some(mut st), true) => {
                st.background_color = Some(rgb(sel_bg_hex).into());
                out.push((a..b, st));
            }
            (Some(st), false) => {
                out.push((a..b, st));
            }
            (None, true) => {
                out.push((a..b, base_sel_style.clone()));
            }
            (None, false) => {}
        }
    }
    out
}

/// 判断字符是否为撤销分词边界（空白与常见中英文标点，保证单步撤销按词/标点/换行自然拆分）。
fn is_word_break_char(c: char) -> bool {
    c.is_whitespace()
        || c.is_ascii_punctuation()
        || matches!(
            c,
            '，' | '。'
                | '、'
                | '；'
                | '：'
                | '！'
                | '？'
                | '（'
                | '）'
                | '【'
                | '】'
                | '《'
                | '》'
                | '“'
                | '”'
                | '‘'
                | '’'
        )
}

/// 对比块内草稿前后快照，将本次改动归类为细粒度原子撤销步（返回 `(步类型, 变更字符数)`）。
fn classify_draft_edit(old: &str, new: &str) -> (AtomicEditKind, usize) {
    let old_bytes = old.as_bytes();
    let new_bytes = new.as_bytes();
    let min_len = old_bytes.len().min(new_bytes.len());

    let mut prefix = 0usize;
    while prefix < min_len && old_bytes[prefix] == new_bytes[prefix] {
        prefix += 1;
    }
    while prefix > 0 && (!old.is_char_boundary(prefix) || !new.is_char_boundary(prefix)) {
        prefix -= 1;
    }

    let mut suffix = 0usize;
    let max_suffix = min_len - prefix;
    while suffix < max_suffix
        && old_bytes[old_bytes.len() - 1 - suffix] == new_bytes[new_bytes.len() - 1 - suffix]
    {
        suffix += 1;
    }
    while suffix > 0
        && (!old.is_char_boundary(old.len() - suffix)
            || !new.is_char_boundary(new.len() - suffix))
    {
        suffix -= 1;
    }

    let removed = &old[prefix..old.len() - suffix];
    let inserted = &new[prefix..new.len() - suffix];
    let rem_chars = removed.chars().count();
    let ins_chars = inserted.chars().count();

    if ins_chars == 0 && rem_chars > 0 {
        if rem_chars == 1 && !removed.contains('\n') && !removed.contains('\r') {
            return (AtomicEditKind::Delete, 1);
        }
        return (AtomicEditKind::Discrete, rem_chars);
    }

    if rem_chars == 0 && ins_chars > 0 {
        if inserted.contains('\n') || inserted.contains('\r') {
            return (AtomicEditKind::Newline, ins_chars);
        }
        if ins_chars == 1 {
            if let Some(ch) = inserted.chars().next() {
                if is_word_break_char(ch) {
                    return (AtomicEditKind::WhitespaceOrPunct, 1);
                }
                return (AtomicEditKind::TypingWord, 1);
            }
        }
        return (AtomicEditKind::Discrete, ins_chars);
    }

    (AtomicEditKind::Discrete, rem_chars.max(ins_chars).max(1))
}

/// 计算字节偏移 `cursor` 所在逻辑行的 `(line_start, line_end)`（自动剥离行尾 `\r`，保证 UTF-8 合法边界）。
fn line_bounds_at(text: &str, cursor: usize) -> (usize, usize) {
    let pos = formatting::clamp_char_boundary(text, cursor.min(text.len()));
    let start = text[..pos].rfind('\n').map(|i| i + 1).unwrap_or(0);
    let mut end = text[pos..]
        .find('\n')
        .map(|i| pos + i)
        .unwrap_or(text.len());
    if end > start && text.as_bytes()[end - 1] == b'\r' {
        end -= 1;
    }
    (start, end)
}

fn iter_line_ranges(text: &str) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\n' {
            let end = if i > start && bytes[i - 1] == b'\r' {
                i - 1
            } else {
                i
            };
            out.push((start, end));
            start = i + 1;
        }
        i += 1;
    }
    let end = if bytes.len() > start && bytes[bytes.len() - 1] == b'\r' {
        bytes.len() - 1
    } else {
        bytes.len()
    };
    out.push((start, end));
    out
}

/// 解析单行反引号代码块围栏（最多 3 个前导空格，至少 3 个 `` ` ``），返回 `(前导缩进, 反引号数, 围栏后内容)`。
fn parse_backtick_fence_line(line: &str) -> Option<(&str, usize, &str)> {
    let indent_len = line.bytes().take_while(|&b| b == b' ').count();
    if indent_len > 3 {
        return None;
    }
    let rest = &line[indent_len..];
    let ticks = rest.bytes().take_while(|&b| b == b'`').count();
    if ticks < 3 {
        return None;
    }
    Some((&line[..indent_len], ticks, &rest[ticks..]))
}

/// 检测光标是否正位于一个开头代码块围栏行（如 ```` ``` ```` 或 ```` ```b ````），
/// 返回 `Some((line_start, line_end, lang_prefix, is_unclosed))`；若位于闭合围栏行或已有代码块内部则返回 `None`。
fn detect_opening_code_fence_at_cursor(
    text: &str,
    cursor: usize,
) -> Option<(usize, usize, String, bool)> {
    let pos = formatting::clamp_char_boundary(text, cursor.min(text.len()));
    let (line_start, line_end) = line_bounds_at(text, pos);
    let cur_line = &text[line_start..line_end];
    let (indent, ticks, after) = parse_backtick_fence_line(cur_line)?;
    let fence_end = line_start + indent.len() + ticks;
    if pos < fence_end {
        return None;
    }
    if after.contains('`') || after.chars().any(char::is_whitespace) {
        return None;
    }

    let lines = iter_line_ranges(text);
    let mut open_before: Option<usize> = None;
    for &(ls, le) in &lines {
        if ls >= line_start {
            break;
        }
        if let Some((_, t, a)) = parse_backtick_fence_line(&text[ls..le]) {
            if let Some(open) = open_before {
                if t >= open && a.trim().is_empty() {
                    open_before = None;
                }
            } else if !a.contains('`') {
                open_before = Some(t);
            }
        }
    }
    if open_before.is_some() {
        return None;
    }

    let mut open_after: Option<usize> = Some(ticks);
    for &(ls, le) in &lines {
        if ls <= line_start {
            continue;
        }
        if let Some((_, t, a)) = parse_backtick_fence_line(&text[ls..le]) {
            if let Some(open) = open_after {
                if t >= open && a.trim().is_empty() {
                    open_after = None;
                }
            } else if !a.contains('`') {
                open_after = Some(t);
            }
        }
    }
    Some((line_start, line_end, after.to_owned(), open_after.is_some()))
}

/// 在开头围栏行按下 `Enter`（或从语言补全浮层确认候选语言）时计算自动闭合结果 `(next_text, next_cursor)`：
/// - ```` ``` ```` / ```` ```lang ```` -> 自动补全尾部 ```` ``` ```` 并将光标置于首尾标记之间的空行；
/// - 已闭合代码块确认语言补全 -> 仅更新开头语言名并将光标移至下一行，不重复插入尾部 ```` ``` ````；
/// - `$$` -> 自动补全为 `"$$\n\n$$"` 并将光标置于首尾 `$$` 之间的空行；
/// - 处于闭合围栏行或代码块内部时返回 `None`，不误触发。
fn compute_auto_close_on_enter(
    text: &str,
    cursor: usize,
    override_lang: Option<&str>,
) -> Option<(String, usize)> {
    let pos = formatting::clamp_char_boundary(text, cursor.min(text.len()));
    let (line_start, line_end) = line_bounds_at(text, pos);
    let cur_line = &text[line_start..line_end];
    let lines = iter_line_ranges(text);

    // 先扫描光标所在行之前是否已处于未闭合代码块内部，并统计此前块外 `$$` 围栏数。
    let mut open_code_before: Option<usize> = None;
    let mut math_fences_before = 0usize;
    for &(ls, le) in &lines {
        if ls >= line_start {
            break;
        }
        let ln = &text[ls..le];
        if let Some((_, t, a)) = parse_backtick_fence_line(ln) {
            if let Some(open) = open_code_before {
                if t >= open && a.trim().is_empty() {
                    open_code_before = None;
                }
            } else if !a.contains('`') {
                open_code_before = Some(t);
            }
        } else if open_code_before.is_none() && ln.trim() == "$$" {
            math_fences_before += 1;
        }
    }

    if open_code_before.is_some() {
        return None;
    }

    // 1) 代码块开头围栏：``` 或 ```lang
    if let Some((indent, ticks, after)) = parse_backtick_fence_line(cur_line) {
        let fence_end = line_start + indent.len() + ticks;
        let at_eol = text[pos.min(line_end)..line_end].trim().is_empty();
        if pos < fence_end || after.contains('`') || (override_lang.is_none() && !at_eol) {
            return None;
        }

        let mut open_after: Option<usize> = Some(ticks);
        for &(ls, le) in &lines {
            if ls <= line_start {
                continue;
            }
            if let Some((_, t, a)) = parse_backtick_fence_line(&text[ls..le]) {
                if let Some(open) = open_after {
                    if t >= open && a.trim().is_empty() {
                        open_after = None;
                    }
                } else if !a.contains('`') {
                    open_after = Some(t);
                }
            }
        }
        let is_unclosed = open_after.is_some();
        if !is_unclosed && override_lang.is_none() {
            return None;
        }

        let lang = override_lang.unwrap_or_else(|| after.trim());
        let ticks_str = "`".repeat(ticks);
        let header = format!("{indent}{ticks_str}{lang}");
        let tail = &text[line_end..];

        if !is_unclosed {
            let nl_len = if tail.starts_with("\r\n") {
                2
            } else if tail.starts_with('\n') {
                1
            } else {
                0
            };
            let next_text = format!("{}{}{}", &text[..line_start], header, tail);
            let next_cursor = line_start + header.len() + nl_len;
            return Some((next_text, next_cursor));
        }

        if tail.trim().is_empty() {
            let next_text = format!(
                "{}{header}\n{indent}\n{indent}{ticks_str}",
                &text[..line_start]
            );
            let next_cursor = line_start + header.len() + 1 + indent.len();
            return Some((next_text, next_cursor));
        }

        let trimmed_tail = tail.trim_end_matches(['\r', '\n']);
        if override_lang.is_some() {
            let nl_len = if tail.starts_with("\r\n") {
                2
            } else if tail.starts_with('\n') {
                1
            } else {
                0
            };
            let next_text = format!(
                "{}{header}{trimmed_tail}\n{indent}{ticks_str}",
                &text[..line_start]
            );
            let next_cursor = line_start + header.len() + nl_len;
            return Some((next_text, next_cursor));
        }

        let next_text = format!(
            "{}{header}\n{indent}{trimmed_tail}\n{indent}{ticks_str}",
            &text[..line_start]
        );
        let next_cursor = line_start + header.len() + 1 + indent.len();
        return Some((next_text, next_cursor));
    }

    // 2) 公式块开头围栏：$$
    if override_lang.is_some() {
        return None;
    }
    let indent_len = cur_line.bytes().take_while(|&b| b == b' ').count();
    if indent_len > 3 || cur_line[indent_len..].trim() != "$$" {
        return None;
    }
    let at_eol = text[pos.min(line_end)..line_end].trim().is_empty();
    if pos < line_start + indent_len + 2 || !at_eol {
        return None;
    }
    // 此前块外已有奇数个 `$$` -> 当前行为闭合围栏，直接放行普通换行。
    if math_fences_before % 2 == 1 {
        return None;
    }

    let mut code_open: Option<usize> = None;
    let mut math_open = true;
    for &(ls, le) in &lines {
        if ls <= line_start {
            continue;
        }
        let ln = &text[ls..le];
        if let Some((_, t, a)) = parse_backtick_fence_line(ln) {
            if let Some(open) = code_open {
                if t >= open && a.trim().is_empty() {
                    code_open = None;
                }
            } else if !a.contains('`') {
                code_open = Some(t);
            }
        } else if code_open.is_none() && ln.trim() == "$$" {
            math_open = !math_open;
        }
    }
    if !math_open {
        return None;
    }

    let indent = &cur_line[..indent_len];
    let tail = &text[line_end..];
    if tail.trim().is_empty() {
        let next_text = format!("{}{indent}$$\n{indent}\n{indent}$$", &text[..line_start]);
        let next_cursor = line_start + indent.len() + 3 + indent.len();
        return Some((next_text, next_cursor));
    }

    let trimmed_tail = tail.trim_end_matches(['\r', '\n']);
    let next_text = format!(
        "{}{indent}$$\n{indent}{trimmed_tail}\n{indent}$$",
        &text[..line_start]
    );
    let next_cursor = line_start + indent.len() + 3 + indent.len();
    Some((next_text, next_cursor))
}

/// 估算左侧边栏当前页签内容总高度（用于展开目录首帧在 GPUI 排版产出 `max_offset` 前即刻显示滚动条）。
fn estimate_sidebar_tab_content_height(
    tab: usize,
    has_workspace: bool,
    folder_entry_count: usize,
    recent_count: usize,
    heading_count: usize,
    has_hard_split: bool,
) -> f32 {
    match tab {
        0 => {
            let mut h = 30.0f32;
            if !has_workspace {
                h += 112.0;
            } else if folder_entry_count == 0 {
                h += 44.0;
            } else {
                let shown = folder_entry_count.min(SIDEBAR_TREE_RENDER_CAP);
                h += (shown as f32) * 28.0;
                if folder_entry_count > shown {
                    h += 26.0;
                }
            }
            if recent_count > 0 {
                h += 36.0 + (recent_count.min(6) as f32) * 27.0;
            }
            h + 12.0
        }
        1 => {
            let body = if heading_count == 0 {
                56.0
            } else {
                (heading_count.min(1024) as f32) * 32.0
            };
            32.0 + body + 12.0
        }
        _ => 390.0 + if has_hard_split { 52.0 } else { 0.0 },
    }
}

#[cfg(test)]
mod editor_interaction_tests {
    use gpui_kit::FontWeight;

    use super::{
        classify_draft_edit, collect_rich_block_plain_text, compute_auto_close_on_enter,
        detect_block_format_label, detect_opening_code_fence_at_cursor,
        estimate_sidebar_tab_content_height, merge_text_selection_highlight,
        reconstruct_gfm_table_markdown, span_highlight, table_markdown_for_copy, AtomicEditKind,
    };
    use crate::markdown::{self, RichNode, SpanStyle};
    use crate::theme::Theme;

    #[test]
    fn merge_text_selection_highlight_keeps_sorted_non_overlapping_utf8_spans() {
        let text = "你好 **世界** 与 `Rust` 编辑器";
        let t = Theme::dark();
        let bold_start = text.find("世界").unwrap();
        let bold_end = bold_start + "世界".len();
        let code_start = text.find("Rust").unwrap();
        let code_end = code_start + "Rust".len();
        let existing = vec![
            (
                bold_start..bold_end,
                span_highlight(SpanStyle::Bold, FontWeight::NORMAL, t).unwrap(),
            ),
            (
                code_start..code_end,
                span_highlight(SpanStyle::Code, FontWeight::NORMAL, t).unwrap(),
            ),
        ];
        // 故意传入非 UTF-8 字符边界字节偏移，验证自动钳位且输出严格递增不重叠。
        let merged = merge_text_selection_highlight(text, existing, 1..(code_start + 2), t);
        assert!(!merged.is_empty());
        let mut prev_end = 0usize;
        for (r, _) in &merged {
            assert!(r.start < r.end);
            assert!(r.start >= prev_end);
            assert!(text.is_char_boundary(r.start));
            assert!(text.is_char_boundary(r.end));
            prev_end = r.end;
        }
    }

    #[test]
    fn detect_block_format_label_identifies_all_common_markdown_blocks() {
        assert_eq!(detect_block_format_label(""), "空白段落");
        assert_eq!(detect_block_format_label("# 一级标题"), "H1 标题");
        assert_eq!(detect_block_format_label("### 三级标题"), "H3 标题");
        assert_eq!(detect_block_format_label("> 引用文本"), "引用块");
        assert_eq!(detect_block_format_label("- [x] 完成任务"), "任务列表");
        assert_eq!(detect_block_format_label("1. 第一项\n2. 第二项"), "有序列表");
        assert_eq!(detect_block_format_label("- 普通列表"), "无序列表");
        assert_eq!(detect_block_format_label("```rust\nfn main() {}\n```"), "代码块");
        assert_eq!(detect_block_format_label("$$\nE = mc^2\n$$"), "公式块");
        assert_eq!(
            detect_block_format_label("| 列A | 列B |\n| --- | --- |\n| 1 | 2 |"),
            "表格"
        );
        assert_eq!(detect_block_format_label("---"), "分割线");
        assert_eq!(detect_block_format_label("普通中文段落"), "正文段落");
    }

    #[test]
    fn table_markdown_copy_preserves_raw_table_and_reconstructs_mixed_blocks() {
        let raw_table = "| 平台 | 架构 |\n| :--- | :---: |\n| Windows | x86_64 |\n| macOS | Universal2 |";
        let parsed = markdown::parse_rich_block(raw_table);
        let Some(RichNode::Table { headers, rows }) = parsed.nodes.first() else {
            panic!("expected table node");
        };
        assert_eq!(table_markdown_for_copy(raw_table, headers, rows), raw_table);

        let rebuilt = reconstruct_gfm_table_markdown(headers, rows);
        assert!(rebuilt.contains("| 平台 | 架构 |"));
        assert!(rebuilt.contains("| --- | --- |"));
        assert!(rebuilt.contains("| macOS | Universal2 |"));

        // 混合块（标题 + 表格）回退为纯表格重建，不混入非表格行
        let mixed = format!("### 表格标题\n{raw_table}");
        let copied = table_markdown_for_copy(&mixed, headers, rows);
        assert!(!copied.contains("### 表格标题"));
        assert!(copied.contains("| Windows | x86_64 |"));
    }

    #[test]
    fn collect_rich_block_plain_text_joins_table_cells_and_nodes_deterministically() {
        let block = markdown::parse_rich_block("| A | B |\n| --- | --- |\n| 1 | 2 |");
        let plain = collect_rich_block_plain_text(&block);
        assert_eq!(plain, "A\tB\n1\t2");

        let math_block = markdown::parse_rich_block("$$\nE = mc^2\n$$");
        let math_plain = collect_rich_block_plain_text(&math_block);
        assert_eq!(math_plain, "$$\nE = mc^2\n$$");
    }

    #[test]
    fn auto_close_code_fence_and_math_fence_on_enter() {
        // 1) 纯 ``` + Enter -> 自动补全尾部 ```，光标停在首尾之间空行
        assert_eq!(
            compute_auto_close_on_enter("```", 3, None),
            Some(("```\n\n```".to_owned(), 4))
        );

        // 2) ```b + 补全确认 bash -> ```bash\n\n``` 且光标停在中间空行
        assert_eq!(
            compute_auto_close_on_enter("```b", 4, Some("bash")),
            Some(("```bash\n\n```".to_owned(), 8))
        );

        // 3) ```rust + Enter（无补全覆盖）-> 自动补全尾部 ```
        assert_eq!(
            compute_auto_close_on_enter("```rust", 7, None),
            Some(("```rust\n\n```".to_owned(), 8))
        );

        // 4) 已闭合代码块更新语言名，绝不重复插入尾部 ```
        let existing = "```py\nprint(1)\n```";
        assert_eq!(
            compute_auto_close_on_enter(existing, 5, Some("python")),
            Some(("```python\nprint(1)\n```".to_owned(), 10))
        );
        // 已闭合代码块无补全覆盖按 Enter -> 返回 None（放行普通换行）
        assert_eq!(compute_auto_close_on_enter(existing, 5, None), None);

        // 5) 光标位于闭合尾部 ``` 行 -> 不误触发自动闭合
        let closed = "```rust\nfn main() {}\n```";
        assert_eq!(detect_opening_code_fence_at_cursor(closed, closed.len()), None);
        assert_eq!(compute_auto_close_on_enter(closed, closed.len(), None), None);

        // 6) $$ + Enter -> 自动补全为标准三行公式源码，光标停在中间空行
        assert_eq!(
            compute_auto_close_on_enter("$$", 2, None),
            Some(("$$\n\n$$".to_owned(), 3))
        );
        // 闭合的 $$ 行按 Enter -> 返回 None
        let closed_math = "$$\nE = mc^2\n$$";
        assert_eq!(
            compute_auto_close_on_enter(closed_math, closed_math.len(), None),
            None
        );
        // 代码块内部的 $$ 绝不误触发公式自动闭合
        let inside_code = "```tex\n$$";
        assert_eq!(
            compute_auto_close_on_enter(inside_code, inside_code.len(), None),
            None
        );
    }

    #[test]
    fn classify_draft_edit_distinguishes_typing_newline_delete_and_discrete() {
        assert_eq!(classify_draft_edit("a", "ab"), (AtomicEditKind::TypingWord, 1));
        assert_eq!(
            classify_draft_edit("ab", "ab "),
            (AtomicEditKind::WhitespaceOrPunct, 1)
        );
        assert_eq!(classify_draft_edit("ab", "ab\n"), (AtomicEditKind::Newline, 1));
        assert_eq!(classify_draft_edit("abc", "ab"), (AtomicEditKind::Delete, 1));
        assert_eq!(
            classify_draft_edit("", "你好世界"),
            (AtomicEditKind::Discrete, 4)
        );
        assert_eq!(
            classify_draft_edit("hello", "world"),
            (AtomicEditKind::Discrete, 5)
        );
    }

    #[test]
    fn sidebar_content_height_estimation_triggers_scrollbar_when_folders_expand() {
        let collapsed = estimate_sidebar_tab_content_height(0, true, 6, 4, 0, false);
        let expanded = estimate_sidebar_tab_content_height(0, true, 55, 6, 0, false);
        assert!(collapsed < 400.0);
        assert!(
            expanded > 1500.0,
            "展开 55 项目录后估算高度 {expanded} 必须明显超出侧栏视口以立即显现滚动条"
        );
        let capped = estimate_sidebar_tab_content_height(0, true, 1800, 0, 0, false);
        let exact_cap = estimate_sidebar_tab_content_height(0, true, 1200, 0, 0, false);
        assert!(capped > exact_cap);
    }
}
