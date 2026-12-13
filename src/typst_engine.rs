//! 内存内 Typst 公式渲染。
//!
//! 输入一条 LaTeX 公式，经 `mitex` 转成 Typst 数学源码，用 Typst 在内存中
//! 排版并光栅化，输出 BGRA 字节序的位图（可直接喂 `gpui::RenderImage`）。
//!
//! 设计约束（对应 `AGENTS.md` 红队铁律）：
//! - 全局 `OnceLock<SharedTypstResources>` 单例，只加载 `typst_assets::fonts()`
//!   内置字体，**绝不扫描系统字体目录**。
//! - `typst_render::render` 传入 `scale * 2.0` 做高分屏超采样。
//! - tiny-skia 输出 RGBA（预乘 alpha），这里原地 `swap(0, 2)` 转 BGRA。
//! - 结果进 `LruCache`（容量 1024），键为 `crate::markdown::math_hash`。
//! - 任何失败都返回 `Err(String)`，不 panic。

use std::borrow::Cow;
use std::num::NonZeroUsize;
use std::sync::{Arc, OnceLock};

use lru::LruCache;
use parking_lot::Mutex;
use typst::diag::FileError;
use typst::foundations::{Bytes, Datetime};
use typst::layout::PagedDocument;
use typst::syntax::{FileId, Source, VirtualPath};
use typst::text::{Font, FontBook};
use typst::utils::LazyHash;
use typst::{Library, World};

/// 渲染好的公式位图，已经是 BGRA 字节序（可直接喂 `gpui::RenderImage`）。
#[derive(Clone, Debug)]
pub struct RenderedFormula {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
    /// 本次渲染耗时（毫秒）：命中缓存时是查表耗时，冷启动时是编译+光栅化耗时。
    pub compile_ms: f64,
    /// 是否命中 LRU 缓存。
    pub cache_hit: bool,
}

/// MiTeX 0.2 运行时作用域模块（完全对齐 Typst 0.13 / `codex 0.1.1`，零外部包依赖）。
///
/// 挂载为不可变内存虚拟文件 `/mitex_scope.typ`：首次渲染由 Typst 编译并进 `comemo` 缓存，
/// 后续渲染直接 O(1) 复用已求值模块，不影响冷启动门禁。
const MITEX_SCOPE_TYP: &str = r##"
#let mitex-color-map = (
  "red": rgb(255, 0, 0),
  "green": rgb(16, 185, 129),
  "blue": rgb(59, 130, 246),
  "cyan": rgb(6, 182, 212),
  "magenta": rgb(236, 72, 153),
  "yellow": rgb(234, 179, 8),
  "black": rgb(0, 0, 0),
  "white": rgb(255, 255, 255),
  "gray": rgb(128, 128, 128),
  "grey": rgb(128, 128, 128),
  "lightgray": rgb(192, 192, 192),
  "darkgray": rgb(64, 64, 64),
  "brown": rgb(165, 42, 42),
  "orange": rgb(249, 115, 22),
  "pink": rgb(236, 72, 153),
  "purple": rgb(168, 85, 247),
  "violet": rgb(168, 85, 247),
  "teal": rgb(0, 128, 128),
  "olive": rgb(128, 128, 0),
)

#let _join-content(arr) = {
  let j = arr.join()
  if j == none { [] } else { j }
}

#let _tex-str(tex) = {
  if type(tex) == str {
    tex
  } else if type(tex) == content {
    if tex.has("text") {
      tex.text
    } else if tex.has("children") {
      let j = tex.children.filter(it => it != [ ] and it != [#sym.zws]).map(_tex-str).join("")
      if j == none { "" } else { j }
    } else if tex.has("body") {
      _tex-str(tex.body)
    } else {
      ""
    }
  } else {
    ""
  }
}

#let _tex-color(model, spec) = {
  let m = if model == none { none } else { _tex-str(model).trim() }
  let s = _tex-str(spec).trim()
  if s == "" { return none }
  if m == none or m == "" {
    if s.starts-with("#") and (s.len() == 4 or s.len() == 7) {
      rgb(s)
    } else {
      mitex-color-map.at(lower(s), default: none)
    }
  } else if m == "HTML" and s.len() == 6 {
    rgb("#" + s)
  } else {
    mitex-color-map.at(lower(s), default: none)
  }
}

#let _tex-len(raw) = {
  let s = _tex-str(raw).trim()
  for unit in (("pt", 1pt), ("mm", 1mm), ("cm", 1cm), ("in", 1in), ("em", 1em), ("ex", 0.5em)) {
    if s.ends-with(unit.at(0)) {
      let num = s.slice(0, s.len() - unit.at(0).len()).trim()
      if num.matches(regex("^-?(\\d+(\\.\\d*)?|\\.\\d+)$")).len() > 0 {
        return float(num) * unit.at(1)
      }
    }
  }
  0pt
}

#let _ignore(..args) = {}

// 根号：\sqrt{x} 与 \sqrt[n]{x}
#let mitexsqrt(..args) = {
  let pos = args.pos()
  if pos.len() == 0 {
    $sqrt(#sym.zws)$
  } else if pos.len() == 1 {
    $sqrt(#pos.at(0))$
  } else {
    let raw = pos.at(0)
    let deg = if type(raw) == content and raw.has("children") {
      raw.children.filter(it => it != [\[] and it != [\]]).join()
    } else {
      raw
    }
    $root(#deg, #pos.at(1))$
  }
}

// 数学样式与字体族
#let mitexdisplay(..args) = math.display(_join-content(args.pos()))
#let mitexinline(..args) = math.inline(_join-content(args.pos()))
#let mitexscript(..args) = math.script(_join-content(args.pos()))
#let mitexsscript(..args) = math.sscript(_join-content(args.pos()))
#let mitexbold(..args) = math.bold(math.upright(_join-content(args.pos())))
#let mitexupright(..args) = math.upright(_join-content(args.pos()))
#let mitexitalic(..args) = math.italic(_join-content(args.pos()))
#let mitexsans(..args) = math.sans(_join-content(args.pos()))
#let mitexfrak(..args) = math.frak(_join-content(args.pos()))
#let mitexmono(..args) = math.mono(_join-content(args.pos()))
#let mitexcal(..args) = math.cal(_join-content(args.pos()))
#let mitexmathbf(it) = math.bold(math.upright(it))
#let mathscr(it) = math.cal(it)
#let scr(it) = math.cal(it)

// 公式内文本命令
#let textmath(it) = text(it)
#let textmd(it) = text(it)
#let textnormal(it) = text(it)
#let textbf(it) = math.bold(it)
#let textit(it) = math.italic(it)
#let textrm(it) = math.upright(it)
#let textup(it) = math.upright(it)
#let textsf(it) = math.sans(it)
#let texttt(it) = math.mono(it)

// 颜色命令（同时兼容 mitex 0.2.4 二参调用与 0.2.8 三参调用）
#let mitexcolor(..args) = {
  let pos = args.pos()
  if pos.len() == 0 { return [] }
  let (c, rest) = if pos.len() >= 3 and (pos.at(0) == none or type(pos.at(0)) == content or type(pos.at(0)) == str) {
    let try3 = _tex-color(pos.at(0), pos.at(1))
    if try3 != none or pos.at(0) == none {
      (try3, _join-content(pos.slice(2)))
    } else {
      (_tex-color(none, pos.at(0)), _join-content(pos.slice(1)))
    }
  } else {
    (_tex-color(none, pos.at(0)), _join-content(pos.slice(1)))
  }
  if c != none { text(fill: c, rest) } else { rest }
}
#let colortext(..args) = {
  let pos = args.pos()
  if pos.len() < 2 { return _join-content(pos) }
  let (c, body) = if pos.len() >= 3 {
    (_tex-color(pos.at(0), pos.at(1)), pos.at(2))
  } else {
    (_tex-color(none, pos.at(0)), pos.at(1))
  }
  if c != none { text(fill: c, body) } else { body }
}
#let mitexcolorbox(..args) = {
  let pos = args.pos()
  if pos.len() < 2 { return _join-content(pos) }
  let (c, body) = if pos.len() >= 3 {
    (_tex-color(pos.at(0), pos.at(1)), pos.at(2))
  } else {
    (_tex-color(none, pos.at(0)), pos.at(1))
  }
  if c != none { box(fill: c, inset: (x: 3pt, y: 2pt), radius: 2pt, $#body$) } else { body }
}
#let colorbox = mitexcolorbox

// 矩阵与多行环境
#let _mat-wrap(delim, ..args) = {
  if args.pos().len() == 0 { $""$ } else { math.mat(delim: delim, ..args) }
}
#let matrix(..args) = _mat-wrap(none, ..args)
#let pmatrix(..args) = _mat-wrap("(", ..args)
#let bmatrix(..args) = _mat-wrap("[", ..args)
#let Bmatrix(..args) = _mat-wrap("{", ..args)
#let vmatrix(..args) = _mat-wrap("|", ..args)
#let Vmatrix(..args) = _mat-wrap(sym.bar.v.double, ..args)
#let smallmatrix(..args) = if args.pos().len() == 0 { $""$ } else { math.inline(math.mat(delim: none, ..args)) }
#let mitexarray(arg0: "c", ..args) = {
  let pos = args.pos()
  if pos.len() == 0 { return $""$ }
  let spec-chars = _tex-str(arg0).clusters().filter(c => c == "l" or c == "c" or c == "r")
  let cols-spec = if spec-chars.len() > 0 { spec-chars } else { ("c",) }
  let rows = if pos.any(r => type(r) == array) {
    pos.map(r => if type(r) == array { r } else { (r,) })
  } else if cols-spec.len() > 1 and pos.len() > 1 {
    (pos,)
  } else {
    pos.map(r => (r,))
  }
  let m = calc.max(1, ..rows.map(r => r.len()))
  let padded = rows.map(r => r + (m - r.len()) * (none,))
  let align-map = ("l": left, "c": center, "r": right)
  let col-aligns = range(m).map(i => align-map.at(cols-spec.at(calc.min(i, cols-spec.len() - 1)), default: center))
  pad(y: 0.2em, grid(
    columns: m,
    align: col-aligns,
    column-gutter: 0.5em,
    row-gutter: 0.45em,
    ..padded.flatten().map(it => if it == none { [] } else { $#it$ })
  ))
}
#let aligned(..args) = if args.pos().len() > 0 {
  pad(y: 0.2em, block(math.op(math.display(_join-content(args.pos())))))
} else { sym.zws }
#let alignedat(arg0: none, ..args) = if args.pos().len() > 0 {
  pad(y: 0.2em, block(math.op(math.display(_join-content(args.pos())))))
} else { sym.zws }
#let rcases = math.cases.with(reverse: true)

// 分式、二项式、上下堆叠与大括号
#let cfrac(num, den) = $display((#num)/(#den))$
#let dfrac(num, den) = $display((#num)/(#den))$
#let tfrac(num, den) = $inline((#num)/(#den))$
#let dbinom(n, k) = $display(binom(#n, #k))$
#let tbinom(n, k) = $inline(binom(#n, #k))$
#let atop(a, b) = $mat(delim: #none, #a; #b)$
#let choose = math.binom
#let brace(n, k) = $mat(delim: "{", #n; #k)$
#let brack(n, k) = $mat(delim: "[", #n; #k)$
#let stackrel(sup, base) = $limits(#base)^(#sup)$
#let overset(sup, base) = $limits(#base)^(#sup)$
#let underset(sub, base) = $limits(#base)_(#sub)$
#let substack(it) = it
#let mitexoverbrace(it) = math.limits(math.overbrace(it))
#let mitexunderbrace(it) = math.limits(math.underbrace(it))
#let mitexoverbracket(it) = math.limits(math.overbracket(it))
#let mitexunderbracket(it) = math.limits(math.underbracket(it))

// 括号尺寸与数学类
#let big(it) = math.lr(size: 1.2em, it)
#let Big(it) = math.lr(size: 1.8em, it)
#let bigg(it) = math.lr(size: 2.4em, it)
#let Bigg(it) = math.lr(size: 3em, it)
#let middle(it) = math.mid(it)
#let lvert = math.class("opening", "|")
#let rvert = math.class("closing", "|")
#let lVert = math.class("opening", sym.bar.v.double)
#let rVert = math.class("closing", sym.bar.v.double)
#let mathbin(it) = math.class("binary", it)
#let mathclose(it) = math.class("closing", it)
#let mathinner(it) = math.class("fence", it)
#let mathop(it) = math.class("unary", it)
#let mathopen(it) = math.class("opening", it)
#let mathord(it) = math.class("normal", it)
#let mathpunct(it) = math.class("punctuation", it)
#let mathrel(it) = math.class("relation", it)

// 删除线、方框、占位符与间距
#let mitexnot(it) = math.cancel(angle: 20deg, it)
#let xcancel = math.cancel.with(cross: true)
#let bcancel = math.cancel.with(inverted: true)
#let sout = math.cancel.with(angle: 90deg)
#let boxed(it) = box(stroke: 0.5pt, inset: 5pt, $#it$)
#let fbox(it) = box(stroke: 0.5pt, inset: 3pt, $#it$)
#let hbox(it) = it
#let phantom(it) = hide(it)
#let hphantom(it) = box(height: 0pt, hide(it))
#let vphantom(it) = box(width: 0pt, hide(it))
#let smash(it) = box(height: 0pt, align(bottom, $#it$))
#let mathclap(it) = box(width: 0pt, $#it$)
#let raisebox(sp, it) = text(baseline: -_tex-len(sp), it)
#let vspace(it) = v(_tex-len(it))
#let hspace(it) = h(_tex-len(it))
#let negthinspace = h(-(3 / 18) * 1em)
#let negthinmedspace = h(-(3 / 18) * 1em)
#let negmedspace = h(-(4 / 18) * 1em)
#let negthickspace = h(-(5 / 18) * 1em)
#let enspace = h(0.5em)

// 扩展重音符号
#let mathring(it) = math.circle(it)
#let overgroup(it) = $accent(#it, \u{0311})$
#let undergroup(it) = $accent(#it, \u{032e})$
#let overleftharpoon(it) = $accent(#it, \u{20d0})$
#let overleftrightarrow(it) = $accent(#it, \u{20e1})$
#let overlinesegment(it) = $accent(#it, \u{20e9})$
#let overrightharpoon(it) = $accent(#it, \u{20d1})$
#let underbar(it) = $underline(#it)$

// 可伸缩带注箭头（零外部包依赖）
#let _xarrow(arrow_sym, it) = $limits(stretch(#arrow_sym))^(#it)$
#let xleftarrow(it) = _xarrow(sym.arrow.l, it)
#let xrightarrow(it) = _xarrow(sym.arrow.r, it)
#let xLeftarrow(it) = _xarrow(sym.arrow.l.double, it)
#let xRightarrow(it) = _xarrow(sym.arrow.r.double, it)
#let xleftrightarrow(it) = _xarrow(sym.arrow.l.r, it)
#let xLeftrightarrow(it) = _xarrow(sym.arrow.l.r.double, it)
#let xhookleftarrow(it) = _xarrow(sym.arrow.l.hook, it)
#let xhookrightarrow(it) = _xarrow(sym.arrow.r.hook, it)
#let xtwoheadleftarrow(it) = _xarrow(sym.arrow.l.twohead, it)
#let xtwoheadrightarrow(it) = _xarrow(sym.arrow.r.twohead, it)
#let xleftharpoonup(it) = _xarrow(sym.harpoon.lt, it)
#let xrightharpoonup(it) = _xarrow(sym.harpoon.rt, it)
#let xleftharpoondown(it) = _xarrow(sym.harpoon.lb, it)
#let xrightharpoondown(it) = _xarrow(sym.harpoon.rb, it)
#let xleftrightharpoons(it) = _xarrow(sym.harpoons.ltrb, it)
#let xrightleftharpoons(it) = _xarrow(sym.harpoons.rtlb, it)
#let xtofrom(it) = _xarrow(sym.arrows.rl, it)
#let xmapsto(it) = _xarrow(sym.arrow.r.bar, it)
#let xlongequal(it) = _xarrow(sym.eq, it)

// 量子狄拉克符号、集合、同余、算符与扩展符号
#let pmod(it) = $quad (mod thick #it)$
#let pod(it) = $quad (#it)$
#let mitexset(it) = $\{#it\}$
#let Set(it) = $lr(\{#it\})$
#let bra(it) = $angle.l #it|$
#let Bra(it) = $lr(angle.l #it|)$
#let ket(it) = $|#it angle.r$
#let Ket(it) = $lr(|#it angle.r)$
#let braket(it) = $angle.l #it angle.r$
#let Braket(it) = $lr(angle.l #it angle.r)$
#let operatorname(it) = math.op(math.upright(it))
#let operatornamewithlimits(it) = math.op(limits: true, math.upright(it))
#let arctg = math.op("arctg")
#let arcctg = math.op("arcctg")
#let ch = math.op("ch")
#let cth = math.op("cth")
#let sh = math.op("sh")
#let th = math.op("th")
#let cosec = math.op("cosec")
#let cotg = math.op("cotg")
#let injlim = math.op("inj\u{2009}lim", limits: true)
#let plim = math.op("plim", limits: true)
#let projlim = math.op("proj\u{2009}lim", limits: true)
#let ngeqq = math.cancel(angle: 20deg, "\u{2267}")
#let nleqslant = math.cancel(angle: 20deg, length: 1em, sym.lt.eq.slant)
#let nleqq = math.cancel(angle: 20deg, "\u{2266}")
#let nsubseteqq = math.cancel(angle: 20deg, length: 1em, "\u{2AC5}")
#let nsupseteqq = math.cancel(angle: 20deg, length: 1em, "\u{2AC6}")
#let smallint = $inline(integral)$
#let thickapprox = $bold(approx)$
#let thicksim = $bold(tilde)$
#let varDelta = $italic(Delta)$
#let varGamma = $italic(Gamma)$
#let varLambda = $italic(Lambda)$
#let varOmega = $italic(Omega)$
#let varPhi = $italic(Phi)$
#let varPi = $italic(Pi)$
#let varPsi = $italic(Psi)$
#let varSigma = $italic(Sigma)$
#let varTheta = $italic(Theta)$
#let varUpsilon = $italic(Upsilon)$
#let varXi = $italic(Xi)$
#let KaTeX = math.upright($K A T E X$)
#let LaTeX = math.upright($L A T E X$)
#let TeX = math.upright($T E X$)

// 文档/编号类指令的静默容错占位
#let mitexlabel = _ignore
#let mitexcaption = _ignore
#let miteximage = _ignore
#let mitexcomment = _ignore
#let mitexbibliography = _ignore
#let mitexcite(it) = $[#_tex-str(it)]$
#let mitexref(it) = $(#_tex-str(it))$
#let title = _ignore
#let author = _ignore
#let date = _ignore
#let usepackage = _ignore
#let thanks = _ignore
#let arraystretch = _ignore
#let bibliographystyle = _ignore
"##;

/// 进程内共享的 Typst 资源：标准库、字体册、字体表、固定主文件 ID 与 MiTeX 运行时作用域模块。
///
/// `LazyHash` 让 `World::library` / `World::book` 返回带惰性哈希的引用，
/// 这是 `typst::World` 的硬性要求。
struct SharedTypstResources {
    library: LazyHash<Library>,
    book: LazyHash<FontBook>,
    fonts: Vec<Font>,
    main_id: FileId,
    scope_id: FileId,
    scope_source: Source,
}

/// 全局单例。首次渲染时初始化，之后所有渲染复用。
fn shared() -> &'static SharedTypstResources {
    static SHARED: OnceLock<SharedTypstResources> = OnceLock::new();
    SHARED.get_or_init(|| {
        // 只加载内置字体（typst-assets 的 fonts feature）。
        let fonts: Vec<Font> = typst_assets::fonts()
            .filter_map(|data| Font::new(Bytes::new(data), 0))
            .collect();
        let book = FontBook::from_fonts(&fonts);

        // 固定虚拟路径：必须以 `/` 开头，`VirtualPath::new` 会做归一化。
        let main_id = FileId::new(None, VirtualPath::new("/formula.typ"));
        let scope_id = FileId::new(None, VirtualPath::new("/mitex_scope.typ"));
        let scope_source = Source::new(scope_id, MITEX_SCOPE_TYP.to_owned());

        SharedTypstResources {
            library: LazyHash::new(Library::default()),
            book: LazyHash::new(book),
            fonts,
            main_id,
            scope_id,
            scope_source,
        }
    })
}

/// 单次渲染的 `World`：主文件内容随公式变化，其余资源来自全局单例。
struct FormulaWorld<'a> {
    resources: &'a SharedTypstResources,
    main: FileId,
    source: Source,
}

impl World for FormulaWorld<'_> {
    fn library(&self) -> &LazyHash<Library> {
        &self.resources.library
    }

    fn book(&self) -> &LazyHash<FontBook> {
        &self.resources.book
    }

    fn main(&self) -> FileId {
        self.main
    }

    fn source(&self, id: FileId) -> Result<Source, FileError> {
        if id == self.main {
            Ok(self.source.clone())
        } else if id == self.resources.scope_id {
            Ok(self.resources.scope_source.clone())
        } else {
            Err(FileError::NotFound(
                id.vpath().as_rooted_path().to_path_buf(),
            ))
        }
    }

    fn file(&self, id: FileId) -> Result<Bytes, FileError> {
        Err(FileError::NotFound(
            id.vpath().as_rooted_path().to_path_buf(),
        ))
    }

    fn font(&self, index: usize) -> Option<Font> {
        self.resources.fonts.get(index).cloned()
    }

    fn today(&self, _offset: Option<i64>) -> Option<Datetime> {
        // 公式模板不依赖日期；返回 None 不会影响编译。
        None
    }
}

/// 结果缓存：`math_hash -> 位图`。
fn cache() -> &'static Mutex<LruCache<u64, Arc<RenderedFormula>>> {
    static CACHE: OnceLock<Mutex<LruCache<u64, Arc<RenderedFormula>>>> = OnceLock::new();
    CACHE.get_or_init(|| {
        // 1024 恒定非零，`unwrap_or` 只是为满足 `NonZeroUsize`，不会 panic。
        let cap = NonZeroUsize::new(1024).unwrap_or(NonZeroUsize::MIN);
        Mutex::new(LruCache::new(cap))
    })
}

/// 把「公式哈希 + 主题」合成缓存键。
///
/// 同一公式在明暗两套配色下是两张不同的位图，键里必须带主题，
/// 否则切换主题后会复用上一套配色的图，暗色下黑字直接隐身。
pub fn cache_key(hash: u64, is_dark: bool) -> u64 {
    if is_dark {
        hash ^ 0xD1B5_4A32_D192_ED03
    } else {
        hash
    }
}

/// 统一公式缓存键：涵盖 `(latex, display, scale, is_dark)`，避免 UI 层与引擎层键不一致。
pub fn formula_key(latex: &str, display: bool, scale: f32, is_dark: bool) -> u64 {
    cache_key(
        crate::markdown::math_hash(latex, display, scale.to_bits()),
        is_dark,
    )
}

/// 同步快路径查询：直接查全局 LRU 缓存，命中时零后台调度延迟、零占位符闪烁。
pub fn lookup_cached(
    latex: &str,
    display: bool,
    scale: f32,
    is_dark: bool,
) -> Option<RenderedFormula> {
    if !scale.is_finite() || scale <= 0.0 || scale > 16.0 {
        return None;
    }
    let key = formula_key(latex, display, scale, is_dark);
    let started = std::time::Instant::now();
    let mut cache = cache().lock();
    let hit = cache.get(&key)?;
    let mut formula = (**hit).clone();
    formula.cache_hit = true;
    formula.compile_ms = started.elapsed().as_secs_f64() * 1000.0;
    Some(formula)
}

/// 通用 Typst 片段缓存键（供 Mermaid 矢量图等复用全局 `OnceLock` 字体册与 BGRA 管线）。
pub fn snippet_key(cache_tag: &str, content: &str, scale: f32, is_dark: bool) -> u64 {
    let mut tagged = String::with_capacity(cache_tag.len() + content.len() + 1);
    tagged.push_str(cache_tag);
    tagged.push('\0');
    tagged.push_str(content);
    cache_key(
        crate::markdown::math_hash(&tagged, true, scale.to_bits()),
        is_dark,
    )
}

/// 同步快路径查询通用 Typst 片段缓存。
pub fn lookup_snippet_cached(
    cache_tag: &str,
    content: &str,
    scale: f32,
    is_dark: bool,
) -> Option<RenderedFormula> {
    if !scale.is_finite() || scale <= 0.0 || scale > 16.0 {
        return None;
    }
    let key = snippet_key(cache_tag, content, scale, is_dark);
    let started = std::time::Instant::now();
    let mut cache = cache().lock();
    let hit = cache.get(&key)?;
    let mut item = (**hit).clone();
    item.cache_hit = true;
    item.compile_ms = started.elapsed().as_secs_f64() * 1000.0;
    Some(item)
}

/// 渲染任意已拼装好的 Typst 页面源码（如 Mermaid 矢量图表），复用 `OnceLock` 字体单例、
/// `scale * 2.0` 超采样、BGRA 转换、全局 LRU 与 `comemo::evict(32)`。
pub fn render_typst_snippet(
    cache_tag: &str,
    cache_content: &str,
    typst_source: &str,
    scale: f32,
    is_dark: bool,
) -> Result<RenderedFormula, String> {
    if !scale.is_finite() || scale <= 0.0 || scale > 16.0 {
        return Err(format!("非法缩放系数: {scale}"));
    }
    let key = snippet_key(cache_tag, cache_content, scale, is_dark);
    let started = std::time::Instant::now();
    {
        let mut cache = cache().lock();
        if let Some(hit) = cache.get(&key) {
            let mut item = (**hit).clone();
            item.cache_hit = true;
            item.compile_ms = started.elapsed().as_secs_f64() * 1000.0;
            return Ok(item);
        }
    }

    let mut rendered = render_typst(typst_source, scale * 2.0)?;
    rendered.compile_ms = started.elapsed().as_secs_f64() * 1000.0;
    rendered.cache_hit = false;
    comemo::evict(32);

    let _ = cache().lock().put(key, Arc::new(rendered.clone()));
    Ok(rendered)
}

/// 带内存资源映射的 `World`（供矢量 PDF 导出内嵌本地图片，严格复用 `OnceLock` 字体单例、零系统字体扫描）。
struct AssetWorld<'a> {
    resources: &'a SharedTypstResources,
    main: FileId,
    source: Source,
    assets: &'a std::collections::HashMap<String, Bytes>,
}

impl World for AssetWorld<'_> {
    fn library(&self) -> &LazyHash<Library> {
        &self.resources.library
    }

    fn book(&self) -> &LazyHash<FontBook> {
        &self.resources.book
    }

    fn main(&self) -> FileId {
        self.main
    }

    fn source(&self, id: FileId) -> Result<Source, FileError> {
        if id == self.main {
            Ok(self.source.clone())
        } else if id == self.resources.scope_id {
            Ok(self.resources.scope_source.clone())
        } else {
            Err(FileError::NotFound(
                id.vpath().as_rooted_path().to_path_buf(),
            ))
        }
    }

    fn file(&self, id: FileId) -> Result<Bytes, FileError> {
        let key = id
            .vpath()
            .as_rooted_path()
            .to_string_lossy()
            .replace('\\', "/");
        if let Some(bytes) = self.assets.get(&key) {
            Ok(bytes.clone())
        } else {
            Err(FileError::NotFound(
                id.vpath().as_rooted_path().to_path_buf(),
            ))
        }
    }

    fn font(&self, index: usize) -> Option<Font> {
        self.resources.fonts.get(index).cloned()
    }

    fn today(&self, _offset: Option<i64>) -> Option<Datetime> {
        None
    }
}

/// 将完整 Typst 源码与内存图片资源编译为 `PagedDocument`（复用全局 `OnceLock` 字体单例，供原生 PDF 导出使用）。
pub fn compile_typst_with_assets(
    source_text: &str,
    raw_assets: &std::collections::HashMap<String, Vec<u8>>,
) -> Result<PagedDocument, String> {
    let resources = shared();
    let source = Source::new(resources.main_id, source_text.to_owned());
    let assets: std::collections::HashMap<String, Bytes> = raw_assets
        .iter()
        .map(|(k, v)| (k.clone(), Bytes::new(v.clone())))
        .collect();
    let world = AssetWorld {
        resources,
        main: resources.main_id,
        source,
        assets: &assets,
    };

    let warned = typst::compile::<PagedDocument>(&world);
    let doc = warned.output.map_err(|errors| {
        if errors.is_empty() {
            return "Typst 编译失败（无诊断信息）".to_owned();
        }
        let mut message = String::new();
        for (i, diagnostic) in errors.iter().enumerate() {
            if i > 0 {
                message.push_str("; ");
            }
            message.push_str(&diagnostic.message);
        }
        message
    })?;
    comemo::evict(32);
    Ok(doc)
}

/// 将 LaTeX 数学源码转为 Typst 数学源码（供 PDF / Typst 导出复用，包含完整的 MiTeX 兼容补丁）。
pub fn convert_latex_for_export(latex: &str, display: bool) -> Result<String, String> {
    convert_latex_to_typst(latex, display, 0)
}

/// 将完整 Typst 源码编译为 `PagedDocument`（复用全局 `OnceLock` 字体册，供 PDF 导出与矢量预览共用）。
pub fn compile_typst_document(source_text: &str) -> Result<PagedDocument, String> {
    let resources = shared();
    let source = Source::new(resources.main_id, source_text.to_owned());
    let world = FormulaWorld {
        resources,
        main: resources.main_id,
        source,
    };

    let warned = typst::compile::<PagedDocument>(&world);
    let doc = warned.output.map_err(|errors| {
        if errors.is_empty() {
            return "Typst 编译失败（无诊断信息）".to_owned();
        }
        let mut message = String::new();
        for (i, diagnostic) in errors.iter().enumerate() {
            if i > 0 {
                message.push_str("; ");
            }
            message.push_str(&diagnostic.message);
        }
        message
    })?;
    comemo::evict(32);
    Ok(doc)
}

/// 当前 LRU 缓存已驻留的公式纹理数，供状态栏与侧栏遥测使用。
pub fn cached_count() -> usize {
    cache().lock().len()
}

/// 渲染一条 LaTeX 公式。`display` 为 true 表示块级 `$$..$$`。
///
/// 失败时返回可读错误字符串，不 panic。
pub fn render_formula(
    latex: &str,
    display: bool,
    scale: f32,
    is_dark: bool,
) -> Result<RenderedFormula, String> {
    // 上限 16 是防御性护栏：避免异常缩放导致 tiny-skia 分配超大 Pixmap 时 panic。
    if !scale.is_finite() || scale <= 0.0 || scale > 16.0 {
        return Err(format!("非法缩放系数: {scale}"));
    }

    // 主题进哈希键：同一公式在明暗两套配色下是两张不同的位图。
    let key = formula_key(latex, display, scale, is_dark);
    let started = std::time::Instant::now();

    // 先查缓存，命中即返回（锁在作用域结束自动释放，不阻塞渲染）。
    {
        let mut cache = cache().lock();
        if let Some(hit) = cache.get(&key) {
            let mut formula = (**hit).clone();
            formula.cache_hit = true;
            formula.compile_ms = started.elapsed().as_secs_f64() * 1000.0;
            return Ok(formula);
        }
    }

    let typst_math = convert_latex_to_typst(latex, display, 0)?;
    let source = build_source(&typst_math, display, is_dark);

    // 高分屏超采样：外部 scale 再乘 2。
    let mut rendered = render_typst(&source, scale * 2.0)?;
    rendered.compile_ms = started.elapsed().as_secs_f64() * 1000.0;
    rendered.cache_hit = false;

    // 控制 comemo 全局缓存水位，避免长时间编辑把内存撑大。
    comemo::evict(32);

    let _ = cache().lock().put(key, Arc::new(rendered.clone()));
    Ok(rendered)
}

/// 将 LaTeX 数学源码转为 Typst 数学源码，额外兼容 `\textcolor{color}{body}`、
/// `mitex 0.2.4` 缺失命令（`\mathscr` / `\smash` / `\tag*` / `gather*` / `multline`）
/// 以及 7 个 Typst 0.13 符号别名对齐。
fn convert_latex_to_typst(latex: &str, display: bool, depth: usize) -> Result<String, String> {
    let pre = preprocess_latex_for_mitex(latex);
    let latex = pre.as_ref();

    if depth > 8 || !latex.contains("\\textcolor") {
        let raw = mitex::convert_math(latex, None)
            .map_err(|err| format!("LaTeX 转 Typst 失败: {err}"))?;
        return Ok(postprocess_mitex_for_typst013(&raw).into_owned());
    }

    // 独立快路径：整条公式就是 `\textcolor{color}{body}`，无需占位符，直接包裹 #text(fill: ...)。
    let trimmed = latex.trim();
    if let Some(after_cmd) = trimmed.strip_prefix("\\textcolor") {
        if let Some((color_raw, after_color)) = parse_braced_arg(after_cmd, 0) {
            if let Some((body_raw, after_body)) = parse_braced_arg(after_cmd, after_color) {
                if after_cmd[after_body..].trim().is_empty() {
                    let inner_typst = convert_latex_to_typst(body_raw, display, depth + 1)?;
                    let inner_trimmed = inner_typst.trim();
                    if inner_trimmed.is_empty() {
                        return Ok(String::new());
                    }
                    if let Some(typst_color) = map_latex_color(color_raw) {
                        return Ok(format!("#text(fill: {typst_color})[${inner_trimmed}$]"));
                    }
                    return Ok(inner_trimmed.to_string());
                }
            }
        }
    }

    // 复合表达式路径：用纯数学下标占位符向 mitex 自校准转换串，杜绝版本差异或多余包裹。
    let mut rewritten = String::with_capacity(latex.len());
    let mut patches: Vec<(String, String)> = Vec::new();
    let mut pos = 0usize;

    while let Some(rel) = latex[pos..].find("\\textcolor") {
        let cmd_start = pos + rel;
        rewritten.push_str(&latex[pos..cmd_start]);
        let after_cmd = cmd_start + "\\textcolor".len();

        let Some((color_raw, after_color)) = parse_braced_arg(latex, after_cmd) else {
            let raw = mitex::convert_math(latex, None)
                .map_err(|err| format!("LaTeX 转 Typst 失败: {err}"))?;
            return Ok(postprocess_mitex_for_typst013(&raw).into_owned());
        };
        let Some((body_raw, after_body)) = parse_braced_arg(latex, after_color) else {
            let raw = mitex::convert_math(latex, None)
                .map_err(|err| format!("LaTeX 转 Typst 失败: {err}"))?;
            return Ok(postprocess_mitex_for_typst013(&raw).into_owned());
        };

        let inner_typst = convert_latex_to_typst(body_raw, display, depth + 1)?;
        let inner_trimmed = inner_typst.trim();
        let replacement = if inner_trimmed.is_empty() {
            String::new()
        } else if let Some(typst_color) = map_latex_color(color_raw) {
            format!("#text(fill: {typst_color})[${inner_trimmed}$]")
        } else {
            inner_trimmed.to_string()
        };

        let marker_latex = format!("v_{{987654{}}}", patches.len());
        let marker_typst = mitex::convert_math(&marker_latex, None)
            .map_err(|err| format!("LaTeX 转 Typst 失败: {err}"))?;
        let marker_pat = marker_typst.trim().to_owned();

        rewritten.push('{');
        rewritten.push_str(&marker_latex);
        rewritten.push('}');
        patches.push((marker_pat, replacement));
        pos = after_body;
    }
    rewritten.push_str(&latex[pos..]);

    let raw_out = mitex::convert_math(&rewritten, None)
        .map_err(|err| format!("LaTeX 转 Typst 失败: {err}"))?;
    let mut typst_out = postprocess_mitex_for_typst013(&raw_out).into_owned();

    for (marker_pat, replacement) in patches {
        if !marker_pat.is_empty() && typst_out.contains(&marker_pat) {
            typst_out = typst_out.replacen(&marker_pat, &replacement, 1);
        }
    }
    Ok(typst_out)
}

/// 预处理 `mitex 0.2.4` 尚未内置的常见 LaTeX 数学指令与环境（无命中时零分配直接借用）。
fn preprocess_latex_for_mitex(latex: &str) -> Cow<'_, str> {
    if !latex.contains("\\mathscr")
        && !latex.contains("\\smash")
        && !latex.contains("\\tag*")
        && !latex.contains("gather*")
        && !latex.contains("multline")
    {
        return Cow::Borrowed(latex);
    }

    let mut s = replace_latex_command(latex, "\\mathscr", "\\mathcal");
    s = replace_latex_command(&s, "\\smash", "\\hbox");
    s = s
        .replace("\\tag*", "\\tag")
        .replace("\\begin{gather*}", "\\begin{gather}")
        .replace("\\end{gather*}", "\\end{gather}")
        .replace("\\begin{multline*}", "\\begin{gathered}")
        .replace("\\end{multline*}", "\\end{gathered}")
        .replace("\\begin{multline}", "\\begin{gathered}")
        .replace("\\end{multline}", "\\end{gathered}");
    Cow::Owned(s)
}

/// 仅在命令词边界（后接非 ASCII 字母）替换 LaTeX 命令名，避免误伤更长命令前缀。
fn replace_latex_command(src: &str, from: &str, to: &str) -> String {
    if !src.contains(from) {
        return src.to_owned();
    }
    let bytes = src.as_bytes();
    let mut out = String::with_capacity(src.len());
    let mut pos = 0usize;
    while let Some(rel) = src[pos..].find(from) {
        let start = pos + rel;
        let end = start + from.len();
        let next_is_alpha = bytes.get(end).is_some_and(|b| b.is_ascii_alphabetic());
        out.push_str(&src[pos..start]);
        if next_is_alpha {
            out.push_str(from);
        } else {
            out.push_str(to);
        }
        pos = end;
    }
    out.push_str(&src[pos..]);
    out
}

/// 修正 `mitex 0.2.4` 产出的 7 个 Typst 0.13 缺失符号别名及 `set(` 保留字冲突（无命中零分配）。
fn postprocess_mitex_for_typst013(typst: &str) -> Cow<'_, str> {
    const SYM_FIXES: &[(&str, &str)] = &[
        ("ohm.inv", "Omega.inv"),
        ("suit.club", "\"\\u{2663}\""),
        ("suit.spade", "\"\\u{2660}\""),
        ("arrow.l.dash", "\"\\u{21e0}\""),
        ("arrow.r.dash", "\"\\u{21e2}\""),
        ("prec.eq.not", "\"\\u{22e0}\""),
        ("succ.eq.not", "\"\\u{22e1}\""),
    ];

    let needs_sym = SYM_FIXES.iter().any(|(from, _)| typst.contains(from));
    let needs_set = typst.contains("set(");
    if !needs_sym && !needs_set {
        return Cow::Borrowed(typst);
    }

    let mut out = typst.to_owned();
    if needs_sym {
        for &(from, to) in SYM_FIXES {
            if out.contains(from) {
                out = replace_typst_ident_token(&out, from, to);
            }
        }
    }
    if needs_set {
        out = replace_typst_call_prefix(&out, "set(", "mitexset(");
    }
    Cow::Owned(out)
}

fn is_typst_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'.'
}

fn replace_typst_ident_token(src: &str, from: &str, to: &str) -> String {
    let bytes = src.as_bytes();
    let mut out = String::with_capacity(src.len() + 16);
    let mut pos = 0usize;
    while let Some(rel) = src[pos..].find(from) {
        let start = pos + rel;
        let end = start + from.len();
        let prev_ok = start == 0 || !is_typst_ident_byte(bytes[start - 1]);
        let next_ok = end == bytes.len() || !is_typst_ident_byte(bytes[end]);
        out.push_str(&src[pos..start]);
        if prev_ok && next_ok {
            out.push_str(to);
        } else {
            out.push_str(from);
        }
        pos = end;
    }
    out.push_str(&src[pos..]);
    out
}

fn replace_typst_call_prefix(src: &str, from: &str, to: &str) -> String {
    let bytes = src.as_bytes();
    let mut out = String::with_capacity(src.len() + 16);
    let mut pos = 0usize;
    while let Some(rel) = src[pos..].find(from) {
        let start = pos + rel;
        let end = start + from.len();
        let prev_ok = start == 0
            || (!is_typst_ident_byte(bytes[start - 1]) && bytes[start - 1] != b'#');
        out.push_str(&src[pos..start]);
        if prev_ok {
            out.push_str(to);
        } else {
            out.push_str(from);
        }
        pos = end;
    }
    out.push_str(&src[pos..]);
    out
}

/// 从 `start` 起跳过空白，解析一对平衡花括号 `{...}`，返回 `(内部切片, 闭合后偏移)`。
fn parse_braced_arg(src: &str, start: usize) -> Option<(&str, usize)> {
    let bytes = src.as_bytes();
    let mut i = start;
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    if bytes.get(i) != Some(&b'{') {
        return None;
    }
    let inner_start = i + 1;
    i = inner_start;
    let mut depth = 1usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => {
                // 跳过转义字符（如 `\{` / `\}`），避免破坏配对计数。
                i += 2;
                continue;
            }
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some((&src[inner_start..i], i + 1));
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// 将常见 LaTeX 颜色名或 `#RRGGBB` 映射为 Typst 颜色表达式。
fn map_latex_color(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if let Some(hex) = trimmed.strip_prefix('#') {
        if (hex.len() == 6 || hex.len() == 3) && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Some(format!("rgb(\"#{hex}\")"));
        }
        return None;
    }
    let expr = match trimmed.to_ascii_lowercase().as_str() {
        "red" => "rgb(255, 0, 0)",
        "blue" => "rgb(59, 130, 246)",
        "green" => "rgb(16, 185, 129)",
        "orange" => "rgb(249, 115, 22)",
        "purple" | "violet" => "rgb(168, 85, 247)",
        "cyan" | "teal" => "rgb(6, 182, 212)",
        "magenta" | "pink" => "rgb(236, 72, 153)",
        "yellow" | "amber" => "rgb(234, 179, 8)",
        "gray" | "grey" => "rgb(148, 163, 184)",
        "white" => "rgb(255, 255, 255)",
        "black" => "rgb(0, 0, 0)",
        _ => return None,
    };
    Some(expr.to_owned())
}

/// 把 Typst 数学源码包进最小页面模板。
///
/// Typst 的规则：`$ x $`（美元符号内侧有空白）是块级公式，
/// `$x$`（紧贴）是行内公式。因此块级加空格、行内不加。
fn build_source(typst_math: &str, display: bool, is_dark: bool) -> String {
    let body = typst_math.trim();
    let mut source = String::with_capacity(body.len() + 128);
    source.push_str("#set page(width: auto, height: auto, margin: 2pt, fill: none)\n");
    // 主题感知 + 基准字号：13.5pt 在 2x 超采样后换回逻辑像素，
    // 与正文 14.5px 视觉接近，块级公式也不会显得单薄。
    source.push_str(if is_dark {
        "#set text(size: 13.5pt, fill: rgb(\"#E2E8F0\"))\n"
    } else {
        "#set text(size: 13.5pt, fill: rgb(\"#1E293B\"))\n"
    });
    // 导入全局单例缓存的 MiTeX 0.2 运行时作用域（mitexsqrt / mitexmathbf / pmatrix 等）。
    source.push_str("#import \"/mitex_scope.typ\": *\n");
    if display {
        source.push_str("$ ");
        source.push_str(body);
        source.push_str(" $");
    } else {
        source.push('$');
        source.push_str(body);
        source.push('$');
    }
    source
}

/// 编译并光栅化一段完整的 Typst 源码，返回 BGRA 位图。
fn render_typst(source_text: &str, pixel_per_pt: f32) -> Result<RenderedFormula, String> {
    let resources = shared();
    let source = Source::new(resources.main_id, source_text.to_owned());
    let world = FormulaWorld {
        resources,
        main: resources.main_id,
        source,
    };

    let warned = typst::compile::<PagedDocument>(&world);
    let document = warned.output.map_err(|errors| {
        if errors.is_empty() {
            return "Typst 编译失败（无诊断信息）".to_owned();
        }
        let mut message = String::new();
        for (i, diagnostic) in errors.iter().enumerate() {
            if i > 0 {
                message.push_str("; ");
            }
            message.push_str(&diagnostic.message);
        }
        message
    })?;

    let page = document
        .pages
        .first()
        .ok_or_else(|| "Typst 编译未产出任何页面".to_owned())?;

    let mut pixmap = typst_render::render(page, pixel_per_pt);
    let width = pixmap.width();
    let height = pixmap.height();
    if width == 0 || height == 0 {
        return Err("渲染结果尺寸为 0".to_owned());
    }

    // tiny-skia 的 Pixmap 是 RGBA（预乘 alpha），原地转成 gpui 需要的 BGRA。
    for px in pixmap.data_mut().chunks_exact_mut(4) {
        px.swap(0, 2);
    }
    let data = pixmap.data().to_vec();
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| "渲染尺寸溢出".to_owned())?;
    if data.len() != expected {
        return Err(format!(
            "像素缓冲区长度异常: {} != {expected}",
            data.len()
        ));
    }

    Ok(RenderedFormula {
        width,
        height,
        bgra: data,
        compile_ms: 0.0,
        cache_hit: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 红队铁律：BGRA 通道顺序。红色字形若被写成 RGBA，会变成「阿凡达蓝」。
    #[test]
    fn bgra_channel_order_is_red_not_blue() {
        // 直接用 Typst 源码，绕过 mitex，避免把转换器的问题混进通道测试。
        let source = "#set page(width: auto, height: auto, margin: 2pt, fill: none)\n\
                      #text(fill: rgb(255, 0, 0))[X]";
        // 8 倍超采样，保证字形笔画内部存在完全不透明像素。
        let image = render_typst(source, 8.0).expect("红色 X 应渲染成功");

        let mut checked = false;
        for px in image.bgra.chunks_exact(4) {
            if px[3] == 255 {
                assert_eq!(px[0], 0, "B 通道必须为 0，否则通道顺序错误（阿凡达蓝）");
                assert_eq!(px[1], 0, "G 通道必须为 0");
                assert_eq!(px[2], 255, "R 通道必须为 255");
                checked = true;
                break;
            }
        }
        assert!(checked, "未找到任何完全不透明的像素，无法验证通道顺序");
    }

    /// 残缺公式必须优雅降级：**不 panic**，成功则尺寸非零，失败则消息非空。
    ///
    /// 注意 mitex 对残缺 LaTeX 是宽容的（`\frac{1}{` 会被补成合法表达式并渲染成功），
    /// 因此这里不断言 `is_err()`——强制报错反而是更差的产品行为。
    #[test]
    fn broken_latex_degrades_without_panic() {
        for bad in [
            "\\frac{1}{",
            "\\begin{matrix}",
            "$$",
            "\\",
            "^_^",
            "",
        ] {
            match render_formula(bad, true, 1.0, true) {
                Ok(image) => assert!(
                    image.width > 0 && image.height > 0,
                    "渲染成功时尺寸必须非零: {bad:?}"
                ),
                Err(message) => assert!(!message.is_empty(), "错误信息不得为空: {bad:?}"),
            }
        }
    }

    /// 同一公式第二次走缓存，结果尺寸一致。
    #[test]
    fn cache_hit_returns_same_dimensions() {
        let first = render_formula("x^2 + y^2", false, 1.0, true).expect("首次渲染应成功");
        let second = render_formula("x^2 + y^2", false, 1.0, true).expect("缓存命中应成功");
        assert_eq!(first.width, second.width);
        assert_eq!(first.height, second.height);
        assert_eq!(first.bgra.len(), second.bgra.len());
        assert!(first.width > 0 && first.height > 0);
    }

    /// 块级公式能成功渲染且尺寸非零。
    #[test]
    fn display_formula_renders() {
        let image = render_formula("\\sum_{n=0}^\\infty \\frac{x^n}{n!}", true, 1.0, true)
            .expect("块级求和公式应渲染成功");
        assert!(image.width > 0, "宽度应大于 0");
        assert!(image.height > 0, "高度应大于 0");
    }

    /// 铁证 3：带色 LaTeX 公式（`\textcolor{red}{E=mc^2}`）必须渲染为纯正 BGRA 红色。
    #[test]
    fn textcolor_red_renders_pure_bgra_red() {
        let image = render_formula(r"\textcolor{red}{E=mc^2}", true, 4.0, true)
            .expect("带色公式应渲染成功");
        assert!(image.width > 0 && image.height > 0);

        let mut found_opaque_red = false;
        for px in image.bgra.chunks_exact(4) {
            if px[3] == 255 {
                assert_eq!(px[0], 0, "B 通道必须为 0（禁止红蓝反转）");
                assert_eq!(px[1], 0, "G 通道必须为 0");
                assert_eq!(px[2], 255, "R 通道必须为 255");
                found_opaque_red = true;
                break;
            }
        }
        assert!(
            found_opaque_red,
            "未找到任何完全不透明红色像素，无法确认 \\textcolor{{red}} 生效"
        );

        // 复合双色公式与 `\text{...}` 文本片段均应无错误渲染。
        let compound = render_formula(
            r"\textcolor{red}{E=mc^2} + \textcolor{blue}{F=ma}",
            true,
            2.0,
            true,
        )
        .expect("复合双色公式应渲染成功");
        assert!(compound.width > 0 && compound.height > 0);

        let with_text = render_formula(r"x = 1 \quad \text{if } x > 0", false, 2.0, true)
            .expect("含 \\text 的公式应渲染成功");
        assert!(with_text.width > 0 && with_text.height > 0);
    }

    /// 同步缓存查询在首次冷编译后必须命中并标记 cache_hit。
    #[test]
    fn lookup_cached_hits_after_cold_render() {
        let expr = r"\alpha^2 + \beta^2 = \gamma_{98765}^2";
        assert!(lookup_cached(expr, false, 1.0, true).is_none());
        let cold = render_formula(expr, false, 1.0, true).expect("冷渲染应成功");
        assert!(!cold.cache_hit);
        let warm = lookup_cached(expr, false, 1.0, true).expect("冷渲染后应命中同步缓存");
        assert!(warm.cache_hit);
        assert_eq!(warm.width, cold.width);
        assert_eq!(warm.height, cold.height);
        assert!(cached_count() >= 1);
    }

    /// 红队回归测试：内置演示文档全部公式 + 50MB 压测矩阵公式 + 常见科技/学术 LaTeX 指令
    /// 必须 100% 编译渲染成功，彻底杜绝 `unknown variable: mitexsqrt / mitexmathbf / pmatrix`。
    #[test]
    fn showcase_and_scientific_formulas_render_cleanly() {
        let cases: &[(&str, &str)] = &[
            (
                "showcase_maxwell_sqrt_mathbf",
                r"\int_0^\infty e^{-x^2} \, dx = \frac{\sqrt{\pi}}{2} \qquad \nabla \times \mathbf{B} = \mu_0 \left( \mathbf{J} + \varepsilon_0 \frac{\partial \mathbf{E}}{\partial t} \right)",
            ),
            (
                "showcase_taylor_pmatrix",
                r"f(x) = \sum_{n=0}^{\infty} \frac{f^{(n)}(a)}{n!}(x-a)^n \quad \Longleftrightarrow \quad \mathbf{H}\psi = \begin{pmatrix} \alpha & \beta & 0 \\ \beta^* & \gamma & \delta \\ 0 & \delta^* & \omega \end{pmatrix} \begin{pmatrix} c_1 \\ c_2 \\ c_3 \end{pmatrix}",
            ),
            (
                "showcase_dual_textcolor_mathbf",
                r"\textcolor{red}{E = mc^2} \qquad + \qquad \textcolor{blue}{\nabla \cdot \mathbf{E} = \frac{\rho}{\varepsilon_0}}",
            ),
            (
                "stress_gen_pmatrix_sum_int",
                r"\begin{pmatrix} a_{11} & \cdots & a_{1n} \\ \vdots & \ddots & \vdots \\ a_{m1} & \cdots & a_{mn} \end{pmatrix} + 42\sum_{k=1}^{n} \int_{0}^{\infty} \frac{1}{x^{2}+1}\,\mathrm{d}x = \frac{\pi}{2}",
            ),
            ("nth_root", r"\sqrt[3]{x^2 + 1} + \sqrt{2}"),
            (
                "all_matrix_envs",
                r"\begin{bmatrix} 1 & 2 \\ 3 & 4 \end{bmatrix} \begin{vmatrix} a & b \\ c & d \end{vmatrix} \begin{Vmatrix} x \\ y \end{Vmatrix} \begin{Bmatrix} u \\ v \end{Bmatrix} \begin{smallmatrix} 1 & 0 \\ 0 & 1 \end{smallmatrix}",
            ),
            (
                "array_and_cases",
                r"\begin{array}{lcr} a & b & c \\ 1 & 2 & 3 \end{array} \quad f(x) = \begin{cases} x^2 & x \ge 0 \\ -x & x < 0 \end{cases} \quad \begin{rcases} x = 1 \\ y = 2 \end{rcases}",
            ),
            (
                "aligned_and_gather_star",
                r"\begin{aligned} a &= b + c \\ d &= e + f \end{aligned} \quad \begin{gather*} x + y = 1 \\ x - y = 0 \end{gather*}",
            ),
            (
                "math_fonts_and_delims",
                r"\mathbb{R}^n \times \mathcal{O} \times \mathscr{L} \times \mathfrak{g} \times \mathsf{T} \times \mathtt{x} + \boldsymbol{\theta} + \big( \Big[ \bigg\{ \Bigg| x \Bigg| \bigg\} \Big] \big)",
            ),
            (
                "physics_arrows_accents_cancel_boxed",
                r"\bra{\psi}\ket{\phi} + \Braket{a | b} \xrightarrow{f} \xLeftrightarrow{\text{def}} \overbrace{a+b}^{k} + \underbrace{x}_{0} + \overset{?}{=} + \underset{x \to 0}{\lim} \cancel{x} + \xcancel{y} + \boxed{E = mc^2}",
            ),
            (
                "typst013_compat_symbols_and_set",
                r"\set{x \in \mathbb{R} \mid x \npreceq y} \quad \mho + \clubsuit + \spadesuit + \smash{x^2} \tag*{1}",
            ),
        ];

        for &(name, latex) in cases {
            let rendered = render_formula(latex, true, 1.0, true)
                .unwrap_or_else(|err| panic!("公式用例 `{name}` 渲染失败: {err}\nLaTeX: {latex}"));
            assert!(
                rendered.width > 0 && rendered.height > 0,
                "公式用例 `{name}` 尺寸必须非零"
            );
        }
    }
}
