//! alacritty_terminal を VT エンジンとして駆動する新しい端末コア。
//!
//! 自作パーサ（control_function）の代わりに `vte::ansi::Processor` で解析し、
//! グリッド・モード・スクロールバック・応答シーケンスを `Term` に委ねる。
//! PTY は portable-pty（Unix=openpty / Windows=ConPTY）。

use std::io::{Read as _, Write as _};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use alacritty_terminal::event::{Event as AlacEvent, EventListener, WindowSize};
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line, Point, Side};
use alacritty_terminal::selection::{Selection as AlacSelection, SelectionType};
use alacritty_terminal::term::{Config, Term};
use alacritty_terminal::vte::ansi::Rgb;
use portable_pty::{ChildKiller, CommandBuilder, MasterPty, PtySize};
#[path = "vt_scroll.rs"]
mod scroll;
use scroll::Processor;

use crate::gt::{parse_gt_message, GtMessage};
use crate::sixel;
use crate::terminal::PositionedImage;

/// PTY master への書き込み口。入力と応答(DA/DSR等)の両方が使うため共有する。
pub type SharedWriter = Arc<Mutex<Box<dyn std::io::Write + Send>>>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ShellLocation {
    Local(PathBuf),
    Remote { host: String, path: PathBuf },
}

/// Scrollback-grid selection endpoints. Lines are absolute grid coordinates:
/// history is negative and the live screen starts at line zero.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct GridSelection {
    pub(crate) start: Point,
    pub(crate) end: Point,
    pub(crate) block: bool,
}

#[derive(Clone, Copy, Debug)]
struct ExpandedSelection {
    selection_type: SelectionType,
    anchor_left: Column,
    anchor_right: Column,
    forward: Option<bool>,
}

fn selection_point_is_valid<T>(term: &Term<T>, point: Point) -> bool {
    point.line >= term.topmost_line()
        && point.line <= term.bottommost_line()
        && point.column.0 < term.columns()
}

fn pixel_selection_point<T>(
    term: &Term<T>,
    x: f64,
    y: f64,
    cell_width: u32,
    cell_height: u32,
) -> Option<(Point, Side)> {
    if !x.is_finite() || !y.is_finite() {
        return None;
    }

    let rows = term.screen_lines();
    let columns = term.columns();
    if rows == 0 || columns == 0 {
        return None;
    }

    let width = cell_width.max(1) as f64;
    let height = cell_height.max(1) as f64;
    let x = x.clamp(0.0, width * columns as f64 - 0.1);
    let screen_line = (y / height).floor().clamp(0.0, (rows - 1) as f64) as usize;
    let cell_x = x / width;
    let column = (cell_x.floor() as usize).min(columns - 1);
    let side = if cell_x.fract() < 0.5 {
        Side::Left
    } else {
        Side::Right
    };
    let line = i32::try_from(screen_line)
        .ok()?
        .checked_sub(i32::try_from(term.grid().display_offset()).ok()?)?;
    let point = Point::new(Line(line), Column(column));

    selection_point_is_valid(term, point).then_some((point, side))
}

fn physical_selection_bounds<T>(
    term: &Term<T>,
    selection_type: SelectionType,
    point: Point,
) -> Option<(Point, Point)> {
    if !selection_point_is_valid(term, point) {
        return None;
    }

    let last_column = term.last_column();
    if selection_type == SelectionType::Lines {
        return Some((
            Point::new(point.line, Column(0)),
            Point::new(point.line, last_column),
        ));
    }

    let row = &term.grid()[point.line];
    let delimiter = |column: Column| {
        let ch = row[column].c;
        ch.is_ascii_punctuation() || ch.is_ascii_whitespace()
    };
    if delimiter(point.column) {
        return Some((point, point));
    }

    let mut left = point.column;
    while left > 0 && !delimiter(left - 1) {
        left -= 1;
    }

    let mut right = point.column;
    while right < last_column && !delimiter(right + 1) {
        right += 1;
    }

    Some((Point::new(point.line, left), Point::new(point.line, right)))
}

fn start_selection_locked<T>(
    term: &mut Term<T>,
    drag: &mut Option<ExpandedSelection>,
    selection_type: SelectionType,
    point: Point,
    side: Side,
) -> bool {
    if !selection_point_is_valid(term, point) {
        term.selection = None;
        *drag = None;
        return false;
    }

    if matches!(
        selection_type,
        SelectionType::Semantic | SelectionType::Lines
    ) {
        let Some((start, end)) = physical_selection_bounds(term, selection_type, point) else {
            term.selection = None;
            *drag = None;
            return false;
        };
        let mut selection = AlacSelection::new(SelectionType::Simple, start, Side::Left);
        selection.update(end, Side::Right);
        term.selection = Some(selection);
        *drag = Some(ExpandedSelection {
            selection_type,
            anchor_left: start.column,
            anchor_right: end.column,
            forward: None,
        });
    } else {
        term.selection = Some(AlacSelection::new(selection_type, point, side));
        *drag = None;
    }

    true
}

fn update_selection_locked<T>(
    term: &mut Term<T>,
    drag: &mut Option<ExpandedSelection>,
    point: Point,
    side: Side,
) -> bool {
    if !selection_point_is_valid(term, point) {
        *drag = None;
        return false;
    }

    let Some(mut expanded) = *drag else {
        if let Some(selection) = term.selection.as_mut() {
            selection.update(point, side);
            return true;
        }
        return false;
    };
    let Some(range) = term
        .selection
        .as_ref()
        .and_then(|selection| selection.to_range(term))
    else {
        *drag = None;
        return false;
    };

    let anchor_line = match expanded.forward {
        Some(false) => range.end.line,
        Some(true) | None => range.start.line,
    };
    let Some((current_start, current_end)) =
        physical_selection_bounds(term, expanded.selection_type, point)
    else {
        *drag = None;
        return false;
    };
    let forward = current_start.line > anchor_line
        || (current_start.line == anchor_line && current_start.column >= expanded.anchor_left);

    let mut selection = if forward {
        AlacSelection::new(
            SelectionType::Simple,
            Point::new(anchor_line, expanded.anchor_left),
            Side::Left,
        )
    } else {
        AlacSelection::new(
            SelectionType::Simple,
            Point::new(anchor_line, expanded.anchor_right),
            Side::Right,
        )
    };
    if forward {
        selection.update(current_end, Side::Right);
    } else {
        selection.update(current_start, Side::Left);
    }
    term.selection = Some(selection);
    expanded.forward = Some(forward);
    *drag = Some(expanded);

    true
}

fn selection_text_from_term<T>(term: &Term<T>, selection: GridSelection) -> String {
    let in_bounds = |point: Point| {
        point.line >= term.topmost_line()
            && point.line <= term.bottommost_line()
            && point.column.0 < term.columns()
    };
    if !in_bounds(selection.start) || !in_bounds(selection.end) {
        return String::new();
    }

    if selection.block {
        let top = selection.start.line.0.min(selection.end.line.0);
        let bottom = selection.start.line.0.max(selection.end.line.0);
        let left = selection.start.column.0.min(selection.end.column.0);
        let right = selection.start.column.0.max(selection.end.column.0);

        (top..=bottom)
            .map(|line| {
                term.bounds_to_string(
                    Point::new(Line(line), Column(left)),
                    Point::new(Line(line), Column(right)),
                )
                .trim_end_matches([' ', '\t'])
                .to_owned()
            })
            .collect::<Vec<_>>()
            .join("\n")
    } else {
        let (start, end) = if selection.start <= selection.end {
            (selection.start, selection.end)
        } else {
            (selection.end, selection.start)
        };
        term.bounds_to_string(start, end)
    }
}

/// alacritty の Term が応答シーケンスを送るときに呼ばれるリスナー。
/// `PtyWrite`(DA/DSR等)・`TextAreaSizeRequest`(CSI14t/16t=ピクセル寸法)・
/// `ColorRequest`(OSC色問い合わせ)に応答する。これらを返さないと、
/// yazi 等の画像オーバーレイが配置寸法を決められず画面がガタつく。
#[derive(Clone)]
pub struct EventProxy {
    writer: SharedWriter,
    winsize: Arc<Mutex<WindowSize>>,
    /// BEL を受けたら立つ。描画側が take_bell で拾って画面を光らせる。
    bell: Arc<AtomicBool>,
    /// アプリが OSC 0/2 で設定した端末タイトル（Claude Code のセッション名など）。
    title: Arc<Mutex<Option<String>>>,
}

impl EventProxy {
    fn reply(&self, text: &str) {
        let _ = self.writer.lock().unwrap().write_all(text.as_bytes());
    }
}

impl EventListener for EventProxy {
    fn send_event(&self, event: AlacEvent) {
        match event {
            AlacEvent::PtyWrite(text) => {
                // alacritty の Primary DA 応答(VT102=`?6c`)に Sixel(4) を足し、
                // 画像対応を申告する。これが無いと yazi 等が Sixel を送らず、
                // Wayland オーバーレイ描画に落ちて画面がガタつく。
                // 52 は OSC 52（クリップボード書き込み）対応の申告。nvim はこれを見て
                // SSH 越しでも OSC 52 でコピーする。
                if text == "\x1b[?6c" {
                    self.reply("\x1b[?62;4;52c"); // VT220 + Sixel + OSC 52
                } else {
                    self.reply(&text);
                }
            }
            AlacEvent::TextAreaSizeRequest(format) => {
                let ws = *self.winsize.lock().unwrap();
                self.reply(&format(ws));
            }
            AlacEvent::ColorRequest(index, format) => {
                self.reply(&format(color_index_to_rgb(index)));
            }
            // OSC 52 の書き込み（SSH 先の nvim 等のコピー）をローカルのクリップボードへ。
            // 読み取りは alacritty の既定（OnlyCopy）で拒否される。
            AlacEvent::Bell => self.bell.store(true, Ordering::SeqCst),
            AlacEvent::Title(title) => *self.title.lock().unwrap() = Some(title),
            AlacEvent::ResetTitle => *self.title.lock().unwrap() = None,
            AlacEvent::ClipboardStore(alacritty_terminal::term::ClipboardType::Clipboard, text) => {
                crate::window::set_clipboard(&text);
            }
            _ => {}
        }
    }
}

/// alacritty の色インデックスを、ユーザ設定パレットの RGB に解決する。
/// 0..=15=ANSI16色 / 16..=231=6x6x6キューブ / 232..=255=グレースケール /
/// 256=前景 / 257=背景 / 258=カーソル。
fn color_index_to_rgb(index: usize) -> Rgb {
    let cfg = &crate::TOYTERM_CONFIG;
    let split = |rgba: u32| Rgb {
        r: ((rgba >> 24) & 0xff) as u8,
        g: ((rgba >> 16) & 0xff) as u8,
        b: ((rgba >> 8) & 0xff) as u8,
    };
    match index {
        0 => split(cfg.color_black),
        1 => split(cfg.color_red),
        2 => split(cfg.color_green),
        3 => split(cfg.color_yellow),
        4 => split(cfg.color_blue),
        5 => split(cfg.color_magenta),
        6 => split(cfg.color_cyan),
        7 => split(cfg.color_white),
        8 => split(cfg.color_bright_black),
        9 => split(cfg.color_bright_red),
        10 => split(cfg.color_bright_green),
        11 => split(cfg.color_bright_yellow),
        12 => split(cfg.color_bright_blue),
        13 => split(cfg.color_bright_magenta),
        14 => split(cfg.color_bright_cyan),
        15 => split(cfg.color_bright_white),
        16..=231 => {
            let i = index as u8 - 16;
            let to = |v: u8| -> u8 {
                if v == 0 {
                    0
                } else {
                    55 + 40 * v
                }
            };
            Rgb {
                r: to((i / 36) % 6),
                g: to((i / 6) % 6),
                b: to(i % 6),
            }
        }
        232..=255 => {
            let v = 8 + 10 * (index as u8 - 232);
            Rgb { r: v, g: v, b: v }
        }
        257 => split(cfg.color_background),
        _ => split(cfg.color_foreground), // 256=前景, 258=カーソル, その他
    }
}

/// alacritty に渡すグリッドサイズ（Dimensions 実装）。
#[derive(Clone, Copy)]
pub struct GridSize {
    pub cols: usize,
    pub lines: usize,
}

impl Dimensions for GridSize {
    fn total_lines(&self) -> usize {
        self.lines
    }
    fn screen_lines(&self) -> usize {
        self.lines
    }
    fn columns(&self) -> usize {
        self.cols
    }
}

/// alacritty_terminal ベースの端末。`term` を描画側と共有する。
pub struct VtTerminal {
    scroll_trace: Arc<Mutex<crate::tui_copy::ScrollTrace>>,
    #[cfg(windows)]
    _state_pipe: Option<crate::state_pipe::StatePipe>,
    pub term: Arc<Mutex<Term<EventProxy>>>,
    writer: SharedWriter,
    master: Box<dyn MasterPty + Send>,
    killer: Box<dyn ChildKiller + Send + Sync>,
    exited: Arc<AtomicBool>,
    dirty: Arc<AtomicBool>,
    bell: Arc<AtomicBool>,
    title: Arc<Mutex<Option<String>>>,
    /// テキスト領域の現在寸法。`TextAreaSizeRequest` 応答に使う（resize で更新）。
    winsize: Arc<Mutex<WindowSize>>,
    /// Sixel で描かれた画像。グリッドとは別に保持し、描画時に重ねる。
    images: Arc<Mutex<Vec<PositionedImage>>>,
    gt_messages: Arc<Mutex<Vec<GtMessage>>>,
    /// 直近の代替画面(Alt Screen)状態。切替時に画像を消すため。
    last_alt: Arc<AtomicBool>,
    /// シェル（PTY 子プロセス）の PID。`cwd()` で /proc を引くために保持。
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    child_pid: Option<u32>,
    shell_location: Arc<Mutex<Option<ShellLocation>>>,
    selection_drag: Mutex<Option<ExpandedSelection>>,
    initial_mutt: bool,
    initial_nvim: bool,
}

fn window_size(cols: usize, lines: usize, cell_w: u16, cell_h: u16) -> WindowSize {
    WindowSize {
        num_cols: cols as u16,
        num_lines: lines as u16,
        cell_width: cell_w,
        cell_height: cell_h,
    }
}

fn selection_delimiters() -> String {
    (0u8..=127)
        .map(char::from)
        .filter(|ch| ch.is_ascii_punctuation() || ch.is_ascii_whitespace())
        .collect()
}

/// PTY バイト列を分割した断片。
enum Seg {
    /// 通常の VT 列。alacritty の Processor へ流す。
    Pass { source_offset: u64, bytes: Vec<u8> },
    /// Sixel の本体（`ESC P …q` と ST を除いた中身）。自前で描画する。
    Sixel(Vec<u8>),
    /// gototerm が読む OSC。OSC 7717 は Phase 8a では抽出だけ行う。
    Osc { code: OscCode, payload: String },
    /// 内容を破棄した OSC。診断上のストリーム境界だけを残す。
    Boundary,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OscCode {
    Cwd,
    Gt,
}

const OSC_MAX_BYTES: usize = 1024 * 1024;

#[derive(Default, Clone, Copy, PartialEq)]
enum SplitState {
    #[default]
    Normal,
    Esc,
    DcsIntro,
    SixelData,
    SixelEsc,
    DcsPass,
    DcsPassEsc,
    OscCode,
    OscData,
    OscEsc,
    OscPass,
    OscPassEsc,
}

/// PTY バイト列から Sixel(DCS) を抜き出す状態機械。チャンクをまたいで状態を保つ。
/// Sixel 以外の DCS（DECRQSS 等）はそのまま Pass に通す。
#[derive(Default)]
struct SixelSplitter {
    state: SplitState,
    intro: Vec<u8>,
    not_sixel: bool,
    payload: Vec<u8>,
    osc_code: Vec<u8>,
    osc_kind: Option<OscCode>,
    osc_discard: bool,
    raw_offset: u64,
}

impl SixelSplitter {
    fn push_pass_byte(
        pass: &mut Vec<u8>,
        pass_offset: &mut Option<u64>,
        source_offset: u64,
        byte: u8,
    ) {
        if pass.is_empty() {
            *pass_offset = Some(source_offset);
        }
        pass.push(byte);
    }

    fn push_pass_slice(
        pass: &mut Vec<u8>,
        pass_offset: &mut Option<u64>,
        source_offset: u64,
        bytes: &[u8],
    ) {
        if bytes.is_empty() {
            return;
        }
        if pass.is_empty() {
            *pass_offset = Some(source_offset);
        }
        pass.extend_from_slice(bytes);
    }

    fn flush_pass(segs: &mut Vec<Seg>, pass: &mut Vec<u8>, pass_offset: &mut Option<u64>) {
        if pass.is_empty() {
            return;
        }
        segs.push(Seg::Pass {
            source_offset: pass_offset.take().expect("pass bytes have a source offset"),
            bytes: std::mem::take(pass),
        });
    }

    fn feed(&mut self, input: &[u8]) -> Vec<Seg> {
        let mut segs: Vec<Seg> = Vec::new();
        let mut pass: Vec<u8> = Vec::new();
        let mut pass_offset = None;

        for &b in input {
            let source_offset = self.raw_offset;
            self.raw_offset = self.raw_offset.saturating_add(1);
            match self.state {
                SplitState::Normal => {
                    if b == 0x1b {
                        self.state = SplitState::Esc;
                    } else {
                        Self::push_pass_byte(&mut pass, &mut pass_offset, source_offset, b);
                    }
                }
                SplitState::Esc => {
                    if b == b'P' {
                        self.state = SplitState::DcsIntro;
                        self.intro.clear();
                        self.not_sixel = false;
                    } else if b == b']' {
                        self.state = SplitState::OscCode;
                        self.osc_code.clear();
                        self.osc_kind = None;
                        self.osc_discard = false;
                    } else {
                        Self::push_pass_byte(
                            &mut pass,
                            &mut pass_offset,
                            source_offset.saturating_sub(1),
                            0x1b,
                        );
                        if b == 0x1b {
                            // ESC ESC: 2つ目を新たな ESC として扱う
                        } else {
                            Self::push_pass_byte(&mut pass, &mut pass_offset, source_offset, b);
                            self.state = SplitState::Normal;
                        }
                    }
                }
                SplitState::DcsIntro => {
                    if (0x40..=0x7e).contains(&b) {
                        if b == b'q' && !self.not_sixel {
                            self.state = SplitState::SixelData;
                            self.payload.clear();
                        } else {
                            // 非Sixel DCS: ここまでを pass に出し ST まで素通し
                            let intro_offset = source_offset
                                .saturating_sub(self.intro.len() as u64)
                                .saturating_sub(2);
                            let mut intro = Vec::with_capacity(self.intro.len() + 3);
                            intro.extend_from_slice(b"\x1bP");
                            intro.extend_from_slice(&self.intro);
                            intro.push(b);
                            Self::push_pass_slice(
                                &mut pass,
                                &mut pass_offset,
                                intro_offset,
                                &intro,
                            );
                            self.state = SplitState::DcsPass;
                        }
                    } else {
                        if (0x20..=0x2f).contains(&b) {
                            self.not_sixel = true; // 中間バイト($ +等) → DECRQSS等
                        }
                        self.intro.push(b);
                    }
                }
                SplitState::SixelData => {
                    if b == 0x07 {
                        Self::flush_pass(&mut segs, &mut pass, &mut pass_offset);
                        segs.push(Seg::Sixel(std::mem::take(&mut self.payload)));
                        self.state = SplitState::Normal;
                    } else if b == 0x1b {
                        self.state = SplitState::SixelEsc;
                    } else {
                        self.payload.push(b);
                    }
                }
                SplitState::SixelEsc => {
                    // ESC '\' = ST。いずれにせよ Sixel は終了。
                    Self::flush_pass(&mut segs, &mut pass, &mut pass_offset);
                    segs.push(Seg::Sixel(std::mem::take(&mut self.payload)));
                    self.state = SplitState::Normal;
                    if b == 0x1b {
                        self.state = SplitState::Esc;
                    } else if b != b'\\' {
                        Self::push_pass_byte(&mut pass, &mut pass_offset, source_offset, b);
                    }
                }
                SplitState::DcsPass => {
                    Self::push_pass_byte(&mut pass, &mut pass_offset, source_offset, b);
                    if b == 0x07 {
                        self.state = SplitState::Normal;
                    } else if b == 0x1b {
                        self.state = SplitState::DcsPassEsc;
                    }
                }
                SplitState::DcsPassEsc => {
                    Self::push_pass_byte(&mut pass, &mut pass_offset, source_offset, b);
                    self.state = if b == b'\\' {
                        SplitState::Normal
                    } else {
                        SplitState::DcsPass
                    };
                }
                SplitState::OscCode => {
                    if b == b';' {
                        self.osc_kind = match self.osc_code.as_slice() {
                            b"7" => Some(OscCode::Cwd),
                            b"7717" => Some(OscCode::Gt),
                            _ => None,
                        };
                        if self.osc_kind.is_some() {
                            self.payload.clear();
                            self.state = SplitState::OscData;
                        } else {
                            let osc_offset = source_offset
                                .saturating_sub(self.osc_code.len() as u64)
                                .saturating_sub(2);
                            let mut prefix = Vec::with_capacity(self.osc_code.len() + 3);
                            prefix.extend_from_slice(b"\x1b]");
                            prefix.extend_from_slice(&self.osc_code);
                            prefix.push(b';');
                            Self::push_pass_slice(&mut pass, &mut pass_offset, osc_offset, &prefix);
                            self.state = SplitState::OscPass;
                        }
                    } else if b == 0x07 {
                        let osc_offset = source_offset
                            .saturating_sub(self.osc_code.len() as u64)
                            .saturating_sub(2);
                        let mut sequence = Vec::with_capacity(self.osc_code.len() + 3);
                        sequence.extend_from_slice(b"\x1b]");
                        sequence.extend_from_slice(&self.osc_code);
                        sequence.push(b);
                        Self::push_pass_slice(&mut pass, &mut pass_offset, osc_offset, &sequence);
                        self.state = SplitState::Normal;
                    } else if b == 0x1b {
                        let osc_offset = source_offset
                            .saturating_sub(self.osc_code.len() as u64)
                            .saturating_sub(2);
                        let mut sequence = Vec::with_capacity(self.osc_code.len() + 3);
                        sequence.extend_from_slice(b"\x1b]");
                        sequence.extend_from_slice(&self.osc_code);
                        sequence.push(b);
                        Self::push_pass_slice(&mut pass, &mut pass_offset, osc_offset, &sequence);
                        self.state = SplitState::OscPassEsc;
                    } else if b.is_ascii_digit() {
                        self.osc_code.push(b);
                    } else {
                        let osc_offset = source_offset
                            .saturating_sub(self.osc_code.len() as u64)
                            .saturating_sub(2);
                        let mut sequence = Vec::with_capacity(self.osc_code.len() + 3);
                        sequence.extend_from_slice(b"\x1b]");
                        sequence.extend_from_slice(&self.osc_code);
                        sequence.push(b);
                        Self::push_pass_slice(&mut pass, &mut pass_offset, osc_offset, &sequence);
                        self.state = SplitState::OscPass;
                    }
                }
                SplitState::OscData => {
                    if b == 0x07 {
                        Self::flush_pass(&mut segs, &mut pass, &mut pass_offset);
                        segs.push(self.finish_osc());
                        self.state = SplitState::Normal;
                    } else if b == 0x1b {
                        self.state = SplitState::OscEsc;
                    } else {
                        self.push_osc_payload(b);
                    }
                }
                SplitState::OscEsc => {
                    if b == b'\\' {
                        Self::flush_pass(&mut segs, &mut pass, &mut pass_offset);
                        segs.push(self.finish_osc());
                        self.state = SplitState::Normal;
                    } else {
                        self.push_osc_payload(0x1b);
                        self.push_osc_payload(b);
                        self.state = SplitState::OscData;
                    }
                }
                SplitState::OscPass => {
                    Self::push_pass_byte(&mut pass, &mut pass_offset, source_offset, b);
                    if b == 0x07 {
                        self.state = SplitState::Normal;
                    } else if b == 0x1b {
                        self.state = SplitState::OscPassEsc;
                    }
                }
                SplitState::OscPassEsc => {
                    Self::push_pass_byte(&mut pass, &mut pass_offset, source_offset, b);
                    self.state = if b == b'\\' {
                        SplitState::Normal
                    } else {
                        SplitState::OscPass
                    };
                }
            }
        }
        Self::flush_pass(&mut segs, &mut pass, &mut pass_offset);
        segs
    }

    fn push_osc_payload(&mut self, b: u8) {
        if self.osc_discard {
            return;
        }
        if self.payload.len() >= OSC_MAX_BYTES {
            self.payload.clear();
            self.osc_discard = true;
        } else {
            self.payload.push(b);
        }
    }

    fn finish_osc(&mut self) -> Seg {
        if self.osc_discard {
            self.payload.clear();
            return Seg::Boundary;
        }
        let Some(code) = self.osc_kind else {
            self.payload.clear();
            return Seg::Boundary;
        };
        let bytes = std::mem::take(&mut self.payload);
        match String::from_utf8(bytes) {
            Ok(payload) => Seg::Osc { code, payload },
            Err(_) => Seg::Boundary,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DiagnosticModes {
    application_cursor: bool,
    alternate_screen: bool,
    mouse: bool,
}

impl DiagnosticModes {
    fn from_term<T>(term: &Term<T>) -> Self {
        use alacritty_terminal::term::TermMode;

        let mode = term.mode();
        Self {
            application_cursor: mode.contains(TermMode::APP_CURSOR),
            alternate_screen: mode.contains(TermMode::ALT_SCREEN),
            mouse: mode.intersects(TermMode::MOUSE_MODE),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Utf8Issue {
    offset: u64,
    modes: DiagnosticModes,
}

impl std::fmt::Debug for Utf8Issue {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_tuple("Utf8Issue")
            .field(&self.offset)
            .field(&self.modes)
            .finish()
    }
}

struct Utf8Diagnostic {
    enabled: bool,
    pending: [u8; 3],
    pending_len: u8,
    pending_modes: Option<DiagnosticModes>,
    stream_offset: u64,
    invalid_count: u64,
    incomplete_count: u64,
}

impl Utf8Diagnostic {
    fn new(enabled: bool) -> Self {
        Self {
            enabled,
            pending: [0; 3],
            pending_len: 0,
            pending_modes: None,
            stream_offset: 0,
            invalid_count: 0,
            incomplete_count: 0,
        }
    }

    fn observe_at(
        &mut self,
        source_offset: u64,
        bytes: &[u8],
        modes: DiagnosticModes,
    ) -> Vec<Utf8Issue> {
        if !self.enabled {
            return Vec::new();
        }

        let mut issues = if source_offset == self.stream_offset {
            Vec::new()
        } else {
            self.finish()
        };
        self.stream_offset = source_offset;
        issues.extend(self.observe(bytes, modes));
        issues
    }

    fn observe(&mut self, bytes: &[u8], modes: DiagnosticModes) -> Vec<Utf8Issue> {
        if !self.enabled || bytes.is_empty() {
            return Vec::new();
        }

        let pending_len = usize::from(self.pending_len);
        let carried_modes = self.pending_modes.take();
        let call_offset = self.stream_offset;
        let base_offset = self.stream_offset.saturating_sub(pending_len as u64);
        self.stream_offset = self.stream_offset.saturating_add(bytes.len() as u64);

        let mut input = Vec::with_capacity(pending_len + bytes.len());
        input.extend_from_slice(&self.pending[..pending_len]);
        input.extend_from_slice(bytes);
        self.pending = [0; 3];
        self.pending_len = 0;

        let mut issues = Vec::new();
        let mut cursor = 0;
        while cursor < input.len() {
            match std::str::from_utf8(&input[cursor..]) {
                Ok(_) => break,
                Err(error) => {
                    cursor += error.valid_up_to();
                    match error.error_len() {
                        Some(invalid_len) => {
                            let offset = base_offset.saturating_add(cursor as u64);
                            let issue = Utf8Issue {
                                offset,
                                modes: if offset < call_offset {
                                    carried_modes.unwrap_or(modes)
                                } else {
                                    modes
                                },
                            };
                            self.invalid_count = self.invalid_count.saturating_add(1);
                            log::warn!(
                                "UTF-8 diagnostic: invalid_sequence_count={} offset={} application_cursor={} alternate_screen={} mouse={}",
                                self.invalid_count,
                                issue.offset,
                                issue.modes.application_cursor,
                                issue.modes.alternate_screen,
                                issue.modes.mouse,
                            );
                            issues.push(issue);
                            cursor += invalid_len;
                        }
                        None => {
                            let incomplete = &input[cursor..];
                            debug_assert!(incomplete.len() <= self.pending.len());
                            self.pending[..incomplete.len()].copy_from_slice(incomplete);
                            self.pending_len = incomplete.len() as u8;
                            let offset = base_offset.saturating_add(cursor as u64);
                            self.pending_modes = Some(if offset < call_offset {
                                carried_modes.unwrap_or(modes)
                            } else {
                                modes
                            });
                            break;
                        }
                    }
                }
            }
        }

        issues
    }

    fn finish(&mut self) -> Vec<Utf8Issue> {
        if !self.enabled || self.pending_len == 0 {
            return Vec::new();
        }

        let issue = Utf8Issue {
            offset: self
                .stream_offset
                .saturating_sub(u64::from(self.pending_len)),
            modes: self
                .pending_modes
                .take()
                .expect("pending UTF-8 prefix has terminal modes"),
        };
        self.pending = [0; 3];
        self.pending_len = 0;
        self.incomplete_count = self.incomplete_count.saturating_add(1);
        log::warn!(
            "UTF-8 diagnostic: incomplete_sequence_count={} offset={} application_cursor={} alternate_screen={} mouse={}",
            self.incomplete_count,
            issue.offset,
            issue.modes.application_cursor,
            issue.modes.alternate_screen,
            issue.modes.mouse,
        );
        vec![issue]
    }
}

fn advance_terminal(processor: &mut Processor, term: &mut Term<EventProxy>, bytes: &[u8]) {
    use alacritty_terminal::grid::Scroll;
    use alacritty_terminal::term::TermMode;
    if !term.mode().contains(TermMode::VI) {
        processor.advance(term, bytes);
        return;
    }
    let cursor = term.vi_mode_cursor;
    let offset = term.grid().display_offset();
    let history = term.history_size();
    // Track a cursor through grid rotation even before the user starts selecting.
    // An ephemeral selection uses the core's rotation rules, independent of the
    // history capacity. It is removed before the grid lock is released.
    let tracking_cursor = term.selection.is_none();
    if tracking_cursor {
        let mut marker = AlacSelection::new(SelectionType::Simple, cursor.point, Side::Left);
        marker.include_all();
        term.selection = Some(marker);
    }
    let selection = term
        .selection
        .as_ref()
        .and_then(|selection| selection.to_range(term));
    let alt = term.mode().contains(TermMode::ALT_SCREEN);
    processor.advance(term, bytes);
    if alt != term.mode().contains(TermMode::ALT_SCREEN) || !term.mode().contains(TermMode::VI) {
        if tracking_cursor {
            term.selection = None;
        }
        return;
    }
    let moved = match (
        selection,
        term.selection
            .as_ref()
            .and_then(|selection| selection.to_range(term)),
    ) {
        (Some(before), Some(after)) => before.start.line.0 - after.start.line.0,
        _ => term.history_size().saturating_sub(history) as i32,
    };
    if tracking_cursor {
        term.selection = None;
    }
    if moved > 0 {
        let desired = (offset + moved as usize).min(term.history_size());
        let delta = desired as i32 - term.grid().display_offset() as i32;
        term.grid_mut().scroll_display(Scroll::Delta(delta));
        term.vi_mode_cursor = cursor;
        term.vi_mode_cursor.point.line = Line(
            (cursor.point.line.0 - moved).clamp(term.topmost_line().0, term.bottommost_line().0),
        );
    }
}

fn advance_pass(
    processor: &mut Processor,
    term: &mut Term<EventProxy>,
    source_offset: u64,
    bytes: &[u8],
    diagnostic: &mut Utf8Diagnostic,
) -> Vec<Utf8Issue> {
    if !diagnostic.enabled {
        advance_terminal(processor, term, bytes);
        return Vec::new();
    }

    let mut issues = Vec::new();
    for (index, byte) in bytes.iter().enumerate() {
        let modes = DiagnosticModes::from_term(term);
        issues.extend(diagnostic.observe_at(
            source_offset.saturating_add(index as u64),
            std::slice::from_ref(byte),
            modes,
        ));
        advance_terminal(processor, term, std::slice::from_ref(byte));
    }
    issues
}

fn advance_pass_or_finish_boundary(
    seg: &Seg,
    processor: &mut Processor,
    term: &Arc<Mutex<Term<EventProxy>>>,
    diagnostic: &mut Utf8Diagnostic,
) -> Vec<Utf8Issue> {
    match seg {
        Seg::Pass {
            source_offset,
            bytes,
        } => advance_pass(
            processor,
            &mut term.lock().unwrap(),
            *source_offset,
            bytes,
            diagnostic,
        ),
        Seg::Sixel(_) | Seg::Osc { .. } | Seg::Boundary => diagnostic.finish(),
    }
}

pub(crate) fn parse_osc7(payload: &str) -> Option<(String, PathBuf)> {
    let rest = payload.strip_prefix("file://")?;
    let slash = rest.find('/')?;
    let (host, path) = rest.split_at(slash);
    let mut path = percent_decode_path(path)?;
    // Windows の file URI は "/C:/Users/..." の形になる（PowerShell からの
    // OSC 7 など）。先頭の "/" を剥がさないと存在しないパスとして扱われる。
    let b = path.as_bytes();
    if b.len() >= 3 && b[0] == b'/' && b[1].is_ascii_alphabetic() && b[2] == b':' {
        path.remove(0);
    }
    Some((host.to_string(), PathBuf::from(path)))
}

fn percent_decode_path(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hi = *bytes.get(i + 1)?;
            let lo = *bytes.get(i + 2)?;
            out.push(hex_value(hi)? << 4 | hex_value(lo)?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn hex_value(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn local_hostname() -> &'static str {
    static HOSTNAME: OnceLock<String> = OnceLock::new();
    HOSTNAME
        .get_or_init(|| {
            #[cfg(target_os = "linux")]
            {
                std::fs::read_to_string("/proc/sys/kernel/hostname")
                    .map(|s| s.trim().to_string())
                    .unwrap_or_default()
            }
            #[cfg(windows)]
            {
                std::env::var("COMPUTERNAME").unwrap_or_default()
            }
            #[cfg(all(not(target_os = "linux"), not(windows)))]
            {
                String::new()
            }
        })
        .as_str()
}

fn push_gt_message(queue: &Arc<Mutex<Vec<GtMessage>>>, message: GtMessage) {
    const GT_QUEUE_MAX: usize = 1000;
    let mut queue = queue.lock().unwrap();
    if queue.len() >= GT_QUEUE_MAX {
        let drop_count = queue.len() + 1 - GT_QUEUE_MAX;
        queue.drain(0..drop_count);
    }
    queue.push(message);
}

pub(crate) fn classify_shell_location(
    host: &str,
    path: PathBuf,
    local_host: &str,
) -> ShellLocation {
    if host.is_empty()
        || host.eq_ignore_ascii_case("localhost")
        || (!local_host.is_empty() && host.eq_ignore_ascii_case(local_host))
    {
        ShellLocation::Local(path)
    } else {
        ShellLocation::Remote {
            host: host.to_string(),
            path,
        }
    }
}

/// Sixel をデコードし、現在のカーソル位置に画像として置く。
/// 画像の高さ分だけカーソルを下げて後続出力と重ならないようにする。
fn place_sixel(
    payload: &[u8],
    term: &Arc<Mutex<Term<EventProxy>>>,
    images: &Arc<Mutex<Vec<PositionedImage>>>,
    winsize: &Arc<Mutex<WindowSize>>,
    processor: &mut Processor,
) {
    let img = sixel::Parser::new().decode(&mut payload.iter().map(|&b| b as char));
    if img.width == 0 || img.height == 0 {
        return;
    }

    let cell_h = winsize.lock().unwrap().cell_height.max(1) as u64;

    let (row, col) = {
        let term = term.lock().unwrap();
        let p = term.grid().cursor.point;
        (p.line.0 as isize, p.column.0 as isize)
    };

    images.lock().unwrap().push(PositionedImage {
        row,
        col,
        width: img.width,
        height: img.height,
        data: img.data,
    });

    let rows = ((img.height + cell_h - 1) / cell_h) as usize;
    let nl = vec![b'\n'; rows];
    let mut term = term.lock().unwrap();
    processor.advance(&mut *term, &nl);
}

impl VtTerminal {
    pub fn new(
        cols: usize,
        lines: usize,
        cell_w: u16,
        cell_h: u16,
        cwd: &std::path::Path,
        command: Option<&[String]>,
    ) -> Self {
        let _ = local_hostname();
        let gt_messages: Arc<Mutex<Vec<GtMessage>>> = Arc::new(Mutex::new(Vec::new()));
        #[cfg(windows)]
        let state_pipe = crate::state_pipe::StatePipe::new(gt_messages.clone());

        let pty_system = portable_pty::native_pty_system();
        let pair = pty_system
            .openpty(pty_size(cols, lines, cell_w, cell_h))
            .expect("openpty");

        // コマンド未指定時は既定シェル。指定が空なら安全側で既定シェルに戻す。
        let mut requested: Vec<String> = command
            .map(<[String]>::to_vec)
            .unwrap_or_else(|| crate::TOYTERM_CONFIG.shell.clone());
        if requested.is_empty() {
            requested = crate::TOYTERM_CONFIG.shell.clone();
        }

        // argv から、環境を整えた CommandBuilder を作る（成功／フォールバックで
        // 同じ環境設定を使うためクロージャに切り出す）。
        let build_cmd = |argv: &[String], cwd: &std::path::Path| -> CommandBuilder {
            let mut cmd = CommandBuilder::new(&argv[0]);
            for arg in &argv[1..] {
                cmd.arg(arg);
            }
            // 親の環境を引き継ぐが、「別端末の正体」を示す変数は落とす。
            // これらが残ると yazi 等が「kitty/ghostty だから画像を出せる」と誤検出し、
            // 画像プロトコル非対応の gototerm で preview のたびに画面が乱れる。
            const STRIP_ENV: &[&str] = &[
                "TERM_PROGRAM",
                "TERM_PROGRAM_VERSION",
                "KITTY_WINDOW_ID",
                "KITTY_PID",
                "KITTY_INSTALLATION_DIR",
                "GHOSTTY_RESOURCES_DIR",
                "GHOSTTY_BIN_DIR",
                "GHOSTTY_SHELL_FEATURES",
                "GHOSTTY_SHELL_INTEGRATION_XDG_DIR",
                "KONSOLE_VERSION",
                "KONSOLE_DBUS_SESSION",
                "KONSOLE_DBUS_SERVICE",
                "KONSOLE_DBUS_WINDOW",
                "VTE_VERSION",
                "WEZTERM_EXECUTABLE",
                "WEZTERM_PANE",
                "WEZTERM_UNIX_SOCKET",
                "WEZTERM_CONFIG_FILE",
                "GOTOTERM_STATE_PIPE",
            ];
            for (key, val) in std::env::vars() {
                if STRIP_ENV.contains(&key.as_str()) {
                    continue;
                }
                cmd.env(key, val);
            }
            // alacritty_terminal は xterm 互換なので xterm-256color を名乗る
            cmd.env("TERM", "xterm-256color");
            // 自分の正体を伝える（画像対応端末と誤認させない）
            cmd.env("TERM_PROGRAM", "gototerm");
            #[cfg(windows)]
            if let Some(pipe) = &state_pipe {
                cmd.env("GOTOTERM_STATE_PIPE", &pipe.name);
            }
            cmd.cwd(cwd);
            cmd
        };

        // 指定コマンドの起動に失敗（例: Windows で `claude` が .cmd シムのため
        // CreateProcess が解決できない）しても、落とさず既定シェルへフォールバックする。
        // 作業フォルダに入れない場合（例: sudo で別ユーザーになったペインで分割し、
        // 権限のないフォルダを引き継いだ）も、ホームフォルダで起動し直す。
        let shell = &crate::TOYTERM_CONFIG.shell;
        let home = crate::launcher::home_dir();
        let mut attempts: Vec<(&[String], &std::path::Path)> =
            vec![(&requested, cwd), (shell, cwd)];
        if let Some(home) = home.as_deref().filter(|h| *h != cwd) {
            attempts.push((&requested, home));
            attempts.push((shell, home));
        }
        let mut spawned = None;
        for (argv, dir) in attempts {
            match pair.slave.spawn_command(build_cmd(argv, dir)) {
                Ok(child) => {
                    spawned = Some(child);
                    break;
                }
                Err(err) => {
                    log::error!("failed to spawn {argv:?} in {}: {err}", dir.display());
                }
            }
        }
        let mut child = spawned.expect("spawn shell");
        let killer = child.clone_killer();
        // 回収スレッドに move する前に PID を控える（cwd 追従に使う）。
        let child_pid = child.process_id();
        let reader = pair.master.try_clone_reader().expect("pty reader");
        let writer: SharedWriter =
            Arc::new(Mutex::new(pair.master.take_writer().expect("pty writer")));
        let master = pair.master;
        drop(pair.slave); // slave を閉じ、子終了時に reader が EOF を受け取れるように

        let winsize = Arc::new(Mutex::new(window_size(cols, lines, cell_w, cell_h)));
        let bell = Arc::new(AtomicBool::new(false));
        let title: Arc<Mutex<Option<String>>> = Default::default();
        let proxy = EventProxy {
            writer: writer.clone(),
            winsize: winsize.clone(),
            bell: bell.clone(),
            title: title.clone(),
        };
        let size = GridSize { cols, lines };
        let term_config = Config {
            scrolling_history: crate::TOYTERM_CONFIG.scrollback_lines,
            semantic_escape_chars: selection_delimiters(),
            ..Config::default()
        };
        let term = Arc::new(Mutex::new(Term::new(term_config, &size, proxy)));

        let exited = Arc::new(AtomicBool::new(false));
        let dirty = Arc::new(AtomicBool::new(true));
        let images: Arc<Mutex<Vec<PositionedImage>>> = Arc::new(Mutex::new(Vec::new()));
        let last_alt = Arc::new(AtomicBool::new(false));
        let shell_location = Arc::new(Mutex::new(None));

        let processor = Processor::new();
        let scroll_trace = processor.trace.clone();

        // 読取スレッド：PTY 出力を Sixel と通常VTに分け、後者を Processor に流す
        {
            let term = term.clone();
            let exited = exited.clone();
            let dirty = dirty.clone();
            let images = images.clone();
            let gt_messages = gt_messages.clone();
            let winsize = winsize.clone();
            let shell_location = shell_location.clone();
            std::thread::spawn(move || {
                let mut processor = processor;
                let mut splitter = SixelSplitter::default();
                let diagnostics_enabled = matches!(
                    std::env::var("GOTOTERM_UTF8_DIAGNOSTICS").as_deref(),
                    Ok("1")
                );
                let mut utf8_diagnostic = Utf8Diagnostic::new(diagnostics_enabled);
                let mut reader = reader;
                let mut buf = [0u8; 4096];
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) => break, // EOF: 子プロセス終了
                        Ok(n) => {
                            for seg in splitter.feed(&buf[..n]) {
                                let _ = advance_pass_or_finish_boundary(
                                    &seg,
                                    &mut processor,
                                    &term,
                                    &mut utf8_diagnostic,
                                );
                                match seg {
                                    Seg::Pass { .. } => {}
                                    Seg::Sixel(payload) => {
                                        place_sixel(
                                            &payload,
                                            &term,
                                            &images,
                                            &winsize,
                                            &mut processor,
                                        );
                                    }
                                    Seg::Osc { code, payload } => {
                                        if code == OscCode::Cwd {
                                            if let Some((host, path)) = parse_osc7(&payload) {
                                                let location = classify_shell_location(
                                                    &host,
                                                    path,
                                                    local_hostname(),
                                                );
                                                *shell_location.lock().unwrap() = Some(location);
                                            }
                                        } else if code == OscCode::Gt {
                                            if let Some(message) = parse_gt_message(&payload) {
                                                push_gt_message(&gt_messages, message);
                                            }
                                        }
                                    }
                                    Seg::Boundary => {}
                                }
                            }
                            dirty.store(true, Ordering::SeqCst);
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    }
                }
                let _ = utf8_diagnostic.finish();
                exited.store(true, Ordering::SeqCst);
            });
        }

        // 子プロセスを回収するスレッド。子の終了を確実な終了シグナルとして使う。
        // Windows の ConPTY では子が終了しても master 読み取りが EOF を返さない
        // ことがあり、reader 側だけに頼ると `exit` で閉じない。ここで終了フラグを立てる。
        {
            let exited = exited.clone();
            let dirty = dirty.clone();
            std::thread::spawn(move || {
                let _ = child.wait();
                exited.store(true, Ordering::SeqCst);
                dirty.store(true, Ordering::SeqCst);
            });
        }

        VtTerminal {
            scroll_trace,
            #[cfg(windows)]
            _state_pipe: state_pipe,
            term,
            writer,
            master,
            killer,
            exited,
            dirty,
            bell,
            title,
            winsize,
            images,
            gt_messages,
            last_alt,
            child_pid,
            shell_location,
            selection_drag: Mutex::new(None),
            initial_mutt: command
                .and_then(|c| c.first())
                .and_then(|p| std::path::Path::new(p).file_stem())
                .is_some_and(|n| n == "mutt" || n == "neomutt"),
            initial_nvim: command
                .and_then(|c| c.first())
                .and_then(|p| std::path::Path::new(p).file_stem())
                .is_some_and(|n| n == "nvim"),
        }
    }

    /// シェルの現在の作業ディレクトリ。Linux では /proc/<pid>/cwd を読むので
    /// `cd` に追従できる。Windows には相当する安全な手段が無いため None を返す
    /// （Phase 4 の OSC 7 シェル統合で対応予定）。呼び出し側でフォールバックする。
    pub fn cwd(&self) -> Option<std::path::PathBuf> {
        match self.location() {
            Some(ShellLocation::Local(path)) => return Some(path),
            Some(ShellLocation::Remote { .. }) => return None,
            None => {}
        }
        #[cfg(target_os = "linux")]
        {
            let pid = self.child_pid?;
            std::fs::read_link(format!("/proc/{pid}/cwd")).ok()
        }
        #[cfg(not(target_os = "linux"))]
        {
            None
        }
    }

    pub(crate) fn foreground_is_mutt(&self) -> bool {
        #[cfg(target_os = "linux")]
        if let Some(pid) = self.master.process_group_leader() {
            if let Ok(name) = std::fs::read_to_string(format!("/proc/{pid}/comm")) {
                return matches!(name.trim(), "mutt" | "neomutt");
            }
        }
        self.initial_mutt
    }

    /// 前面にいるのが起動したシェル自身か（何かのコマンドを動かしている最中でないか）。
    /// Linux 以外は調べられないので true（呼び出し側で TUI の画面かどうかも見る）。
    pub(crate) fn foreground_is_shell(&self) -> bool {
        #[cfg(target_os = "linux")]
        if let (Some(leader), Some(child)) = (self.master.process_group_leader(), self.child_pid) {
            return leader as i64 == child as i64;
        }
        true
    }

    pub(crate) fn foreground_is_nvim(&self) -> bool {
        #[cfg(target_os = "linux")]
        if let Some(pid) = self.master.process_group_leader() {
            if let Ok(name) = std::fs::read_to_string(format!("/proc/{pid}/comm")) {
                return name.trim() == "nvim";
            }
        }
        self.initial_nvim
    }

    pub fn location(&self) -> Option<ShellLocation> {
        self.shell_location.lock().unwrap().clone()
    }

    pub fn take_gt_messages(&self) -> Vec<GtMessage> {
        std::mem::take(&mut *self.gt_messages.lock().unwrap())
    }

    /// 前回以降に画面内容が変わったか（変わっていれば true を返し、フラグを下げる）。
    pub(crate) fn mark_dirty(&self) {
        self.dirty.store(true, Ordering::SeqCst);
    }

    pub fn take_dirty(&self) -> bool {
        self.dirty.swap(false, Ordering::SeqCst)
    }

    /// アプリが設定した端末タイトル。
    pub fn title(&self) -> Option<String> {
        self.title.lock().unwrap().clone()
    }

    /// 前回以降に BEL を受けたか（受けていれば true を返し、フラグを下げる）。
    pub fn take_bell(&self) -> bool {
        self.bell.swap(false, Ordering::SeqCst)
    }

    /// 現在の端末サイズ (columns, screen_lines)。
    pub fn size(&self) -> (usize, usize) {
        use alacritty_terminal::grid::Dimensions as _;
        let term = self.term.lock().unwrap();
        (term.columns(), term.screen_lines())
    }

    pub fn mouse_mode(&self) -> bool {
        use alacritty_terminal::term::TermMode;
        self.term
            .lock()
            .unwrap()
            .mode()
            .intersects(TermMode::MOUSE_MODE)
    }

    /// 代替画面(Alt Screen)中か。nvim/less 等の全画面 TUI で true。
    pub fn alt_screen(&self) -> bool {
        use alacritty_terminal::term::TermMode;
        self.term
            .lock()
            .unwrap()
            .mode()
            .contains(TermMode::ALT_SCREEN)
    }

    pub fn application_cursor_mode(&self) -> bool {
        use alacritty_terminal::term::TermMode;
        self.term
            .lock()
            .unwrap()
            .mode()
            .contains(TermMode::APP_CURSOR)
    }

    pub fn sgr_mouse(&self) -> bool {
        use alacritty_terminal::term::TermMode;
        self.term
            .lock()
            .unwrap()
            .mode()
            .contains(TermMode::SGR_MOUSE)
    }

    pub fn bracketed_paste(&self) -> bool {
        use alacritty_terminal::term::TermMode;
        self.term
            .lock()
            .unwrap()
            .mode()
            .contains(TermMode::BRACKETED_PASTE)
    }

    /// スクロールバック（履歴）を消去する。
    /// 端末を初期状態に戻す（文字化け・色の崩れ・モードの残りを直す）。
    /// 画面と履歴も消える。シェル自体はそのまま動き続ける。
    pub(crate) fn reset(&self) {
        use alacritty_terminal::vte::ansi::Handler as _;
        let mut term = self.term.lock().unwrap();
        term.reset_state();
        *self.selection_drag.lock().unwrap() = None;
        self.dirty.store(true, Ordering::SeqCst);
    }

    pub fn clear_history(&self) {
        let mut term = self.term.lock().unwrap();
        term.grid_mut().clear_history();
        term.selection = None;
        *self.selection_drag.lock().unwrap() = None;
        self.dirty.store(true, Ordering::SeqCst);
    }

    /// スクロールバック表示を delta 行ぶん動かす（正で過去方向＝上）。
    pub fn scroll(&self, delta: i32) {
        use alacritty_terminal::grid::Scroll;
        let mut term = self.term.lock().unwrap();
        let cursor = term.vi_mode_cursor;
        let selection = term.selection.clone();
        term.scroll_display(Scroll::Delta(delta));
        if term.mode().contains(alacritty_terminal::term::TermMode::VI) {
            term.vi_mode_cursor = cursor;
            term.selection = selection;
        }
        self.dirty.store(true, Ordering::SeqCst);
    }

    pub(crate) fn copy_mode_active(&self) -> bool {
        self.term
            .lock()
            .unwrap()
            .mode()
            .contains(alacritty_terminal::term::TermMode::VI)
    }

    pub(crate) fn toggle_copy_mode(&self) {
        let mut term = self.term.lock().unwrap();
        term.toggle_vi_mode();
        if term.mode().contains(alacritty_terminal::term::TermMode::VI) {
            term.selection = None;
        }
        self.dirty.store(true, Ordering::SeqCst);
    }

    pub(crate) fn copy_mode_motion(&self, motion: alacritty_terminal::vi_mode::ViMotion) {
        self.term.lock().unwrap().vi_motion(motion);
        self.dirty.store(true, Ordering::SeqCst);
    }

    pub(crate) fn copy_mode_edge(&self, oldest: bool) {
        let mut term = self.term.lock().unwrap();
        let line = if oldest {
            term.topmost_line()
        } else {
            term.bottommost_line()
        };
        let column = term.vi_mode_cursor.point.column;
        term.vi_goto_point(Point::new(line, column));
        self.dirty.store(true, Ordering::SeqCst);
    }

    pub(crate) fn copy_mode_page(&self, up: bool) {
        let rows = self.size().1 / 2;
        let motion = if up {
            alacritty_terminal::vi_mode::ViMotion::Up
        } else {
            alacritty_terminal::vi_mode::ViMotion::Down
        };
        for _ in 0..rows.max(1) {
            self.copy_mode_motion(motion);
        }
    }

    pub(crate) fn copy_mode_select(&self, kind: SelectionType) {
        let mut term = self.term.lock().unwrap();
        if term
            .selection
            .as_ref()
            .is_some_and(|selection| selection.ty == kind)
        {
            term.selection = None;
        } else {
            let mut selection = AlacSelection::new(kind, term.vi_mode_cursor.point, Side::Left);
            selection.include_all();
            term.selection = Some(selection);
        }
        self.dirty.store(true, Ordering::SeqCst);
    }

    /// コピーモードで履歴を文字検索し、見つかった箇所へカーソルを移して選択する
    /// （そのまま y でコピーできる）。`skip_current` は n/N 用で、今いる一致を飛ばす。
    /// 見つからなければ false。入力はそのままの文字として探す（正規表現にしない）。
    pub(crate) fn copy_mode_search(&self, query: &str, forward: bool, skip_current: bool) -> bool {
        use alacritty_terminal::index::{Boundary, Direction};
        use alacritty_terminal::term::search::RegexSearch;
        if query.is_empty() {
            return false;
        }
        let Ok(mut regex) = RegexSearch::new(&escape_search_text(query)) else {
            return false;
        };
        let mut term = self.term.lock().unwrap();
        let cursor = term.vi_mode_cursor.point;
        let (origin, direction, side) = match (forward, skip_current) {
            (true, true) => (
                cursor.add(&*term, Boundary::None, 1),
                Direction::Right,
                Side::Left,
            ),
            (true, false) => (cursor, Direction::Right, Side::Left),
            (false, true) => (
                cursor.sub(&*term, Boundary::None, 1),
                Direction::Left,
                Side::Right,
            ),
            (false, false) => (cursor, Direction::Left, Side::Right),
        };
        let Some(found) = term.search_next(&mut regex, origin, direction, side, None) else {
            return false;
        };
        let (start, end) = if found.start() <= found.end() {
            (*found.start(), *found.end())
        } else {
            (*found.end(), *found.start())
        };
        term.vi_goto_point(start);
        let mut selection = AlacSelection::new(SelectionType::Simple, start, Side::Left);
        selection.update(end, Side::Right);
        term.selection = Some(selection);
        self.dirty.store(true, Ordering::SeqCst);
        true
    }

    /// 現在のスクロールバック表示量（行）。0=最下部。選択を絶対行に
    /// 固定してスクロール追従させるために使う。
    pub fn display_offset(&self) -> usize {
        self.term.lock().unwrap().grid().display_offset()
    }

    /// スクロールバー用の (表示位置, 履歴の行数, 画面の行数)。
    pub fn scroll_position(&self) -> (usize, usize, usize) {
        let term = self.term.lock().unwrap();
        (
            term.grid().display_offset(),
            term.history_size(),
            term.screen_lines(),
        )
    }

    #[cfg(test)]
    pub(crate) fn start_selection(
        &self,
        selection_type: SelectionType,
        point: Point,
        side: Side,
    ) -> bool {
        let mut term = self.term.lock().unwrap();
        let mut drag = self.selection_drag.lock().unwrap();
        start_selection_locked(&mut term, &mut drag, selection_type, point, side)
    }

    pub(crate) fn start_selection_at_pixel(
        &self,
        selection_type: SelectionType,
        x: f64,
        y: f64,
        cell_width: u32,
        cell_height: u32,
    ) -> bool {
        let mut term = self.term.lock().unwrap();
        let mut drag = self.selection_drag.lock().unwrap();
        let Some((point, side)) = pixel_selection_point(&term, x, y, cell_width, cell_height)
        else {
            term.selection = None;
            *drag = None;
            return false;
        };

        start_selection_locked(&mut term, &mut drag, selection_type, point, side)
    }

    #[cfg(test)]
    pub(crate) fn update_selection(&self, point: Point, side: Side) -> bool {
        let mut term = self.term.lock().unwrap();
        let mut drag = self.selection_drag.lock().unwrap();
        update_selection_locked(&mut term, &mut drag, point, side)
    }

    pub(crate) fn update_selection_at_pixel(
        &self,
        x: f64,
        y: f64,
        cell_width: u32,
        cell_height: u32,
    ) -> bool {
        let mut term = self.term.lock().unwrap();
        let mut drag = self.selection_drag.lock().unwrap();
        let Some((point, side)) = pixel_selection_point(&term, x, y, cell_width, cell_height)
        else {
            *drag = None;
            return false;
        };

        update_selection_locked(&mut term, &mut drag, point, side)
    }

    pub(crate) fn grid_selection(&self) -> Option<GridSelection> {
        let term = self.term.lock().unwrap();
        let range = term.selection.as_ref()?.to_range(&term)?;
        Some(GridSelection {
            start: range.start,
            end: range.end,
            block: range.is_block,
        })
    }

    pub(crate) fn clear_selection(&self) {
        self.term.lock().unwrap().selection = None;
        *self.selection_drag.lock().unwrap() = None;
    }

    /// Copy the logical grid range without consulting the current viewport.
    #[allow(dead_code)] // Explicit-range API retained for callers/tests; UI copy uses atomic tracking.
    pub(crate) fn selection_text(&self, selection: GridSelection) -> String {
        let term = self.term.lock().unwrap();
        selection_text_from_term(&term, selection)
    }

    pub(crate) fn tracked_selection_text(&self) -> Option<(GridSelection, String)> {
        let term = self.term.lock().unwrap();
        let range = term.selection.as_ref()?.to_range(&term)?;
        let selection = GridSelection {
            start: range.start,
            end: range.end,
            block: range.is_block,
        };
        let text = selection_text_from_term(&term, selection);
        Some((selection, text))
    }

    /// スクロールバックを最下部（現在）に戻す。キー入力時に呼ぶ。
    pub fn scroll_to_bottom(&self) {
        use alacritty_terminal::grid::Scroll;
        self.term.lock().unwrap().scroll_display(Scroll::Bottom);
        self.dirty.store(true, Ordering::SeqCst);
    }

    /// ユーザー入力などを PTY master に書く。
    pub fn write(&self, data: &[u8]) {
        let _ = self.writer.lock().unwrap().write_all(data);
    }

    /// 端末サイズを変更する（カーネル側＋グリッド側）。
    pub fn resize(&self, cols: usize, lines: usize, cell_w: u16, cell_h: u16) {
        let _ = self.master.resize(pty_size(cols, lines, cell_w, cell_h));
        self.term.lock().unwrap().resize(GridSize { cols, lines });
        *self.winsize.lock().unwrap() = window_size(cols, lines, cell_w, cell_h);
        // グリッドを再フローしただけでは PTY 出力が無く dirty が立たないため、
        // 明示的に dirty にして即再描画させる。これが無いと次の出力（Enter 等）まで
        // 旧サイズの画面が残る（Wayland はコンポジタ再描画で隠れていた）。
        self.dirty.store(true, Ordering::SeqCst);
    }

    pub fn kill(&mut self) {
        let _ = self.killer.kill();
    }

    pub fn has_exited(&self) -> bool {
        self.exited.load(Ordering::SeqCst)
    }
}

// ============================================================================
// 描画アダプタ：alacritty のグリッドを既存の描画形式(Line/Cell)へ変換する
// ============================================================================

/// 検索語を正規表現の記号として扱わず、そのままの文字として探すための変換。
pub(crate) fn escape_search_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if "\\.+*?()|[]{}^$#&-~".contains(ch) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

use crate::terminal::{
    Cell as TCell, Color as TColor, Cursor as TCursor, CursorStyle, GraphicAttribute, Line as TLine,
};
use alacritty_terminal::term::cell::Flags;
use vte::ansi::{Color as AColor, CursorShape, NamedColor};

fn is_link_token(c: char) -> bool {
    !c.is_whitespace()
        && c != '\0'
        && !matches!(
            c,
            '"' | '\'' | '<' | '>' | '`' | '(' | ')' | '[' | ']' | '{' | '}' | '|' | '│'
        )
}

/// 1行ぶんの文字（1要素＝画面の1列。全角後半は '\0'）。
fn row_chars(term: &Term<EventProxy>, line: Line) -> Vec<char> {
    let grid = term.grid();
    (0..term.columns())
        .map(|col| {
            let cell = &grid[line][Column(col)];
            if cell
                .flags
                .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
            {
                '\0'
            } else {
                cell.c
            }
        })
        .collect()
}

/// 自動折り返しをつないだ位置のトークン。
struct WrappedToken {
    text: String,
    first: Line,
    last: Line,
    /// トークンの前（先頭行）に空白と枠線しかないか。
    at_line_start: bool,
    /// トークンの後（末尾行）に空白と枠線しかないか。
    at_line_end: bool,
}

/// 表示位置 (row, col) を grid の Point に直す。範囲外は None。
fn display_point(term: &Term<EventProxy>, row: usize, col: usize) -> Option<Point> {
    if row >= term.screen_lines() || col >= term.columns() {
        return None;
    }
    let grid = term.grid();
    let line = Line(row as i32 - grid.display_offset() as i32);
    let mut point = Point::new(line, Column(col));
    if grid[point].flags.contains(Flags::WIDE_CHAR_SPACER) && col > 0 {
        point.column = Column(col - 1);
    }
    Some(point)
}

fn wrapped_token(term: &Term<EventProxy>, point: Point) -> Option<WrappedToken> {
    let grid = term.grid();
    let line = point.line;
    let last_col = Column(term.columns() - 1);
    let mut first = line;
    while first > term.topmost_line()
        && grid[Line(first.0 - 1)][last_col]
            .flags
            .contains(Flags::WRAPLINE)
    {
        first -= 1;
    }
    let mut last = line;
    while last < term.bottommost_line() && grid[last][last_col].flags.contains(Flags::WRAPLINE) {
        last += 1;
    }
    let mut chars = Vec::new();
    for row in first.0..=last.0 {
        chars.extend(row_chars(term, Line(row)));
    }
    let index = (line.0 - first.0) as usize * term.columns() + point.column.0;
    if !is_link_token(chars[index]) {
        return None;
    }
    let mut start = index;
    while start > 0 && (is_link_token(chars[start - 1]) || chars[start - 1] == '\0') {
        start -= 1;
    }
    let mut end = index + 1;
    while end < chars.len() && (is_link_token(chars[end]) || chars[end] == '\0') {
        end += 1;
    }
    let blank = |c: &char| c.is_whitespace() || matches!(c, '\0' | '│' | '|');
    Some(WrappedToken {
        text: chars[start..end].iter().filter(|c| **c != '\0').collect(),
        first,
        last,
        at_line_start: chars[..start].iter().all(blank),
        at_line_end: chars[end..].iter().all(blank),
    })
}

fn trim_link_punctuation(token: &str) -> &str {
    token.trim_end_matches(['.', ',', ';', ':', '!', '?', '。', '、'])
}

/// 表示位置のリンクを端末グリッドから取得する。OSC 8 と自動折り返しを保持する。
fn url_at(term: &Term<EventProxy>, row: usize, col: usize) -> Option<String> {
    let point = display_point(term, row, col)?;
    let is_web_url = |url: &str| {
        (url.starts_with("https://") || url.starts_with("http://"))
            && !url.chars().any(char::is_control)
    };
    if let Some(link) = term.grid()[point].hyperlink() {
        return is_web_url(link.uri()).then(|| link.uri().to_owned());
    }
    let token = wrapped_token(term, point)?;
    let token = trim_link_punctuation(&token.text);
    is_web_url(token).then(|| token.to_owned())
}

/// 表示位置にあるファイルパスの候補（長い順）。Claude Code などの TUI は長いパスを
/// 自前の改行で折り返すので、行末/行頭に接するトークンは前後の行とつないだ形も返す。
/// どれが本物かは呼び出し側がファイルの存在で決める。
fn path_candidates_at(term: &Term<EventProxy>, row: usize, col: usize) -> Vec<String> {
    let Some(point) = display_point(term, row, col) else {
        return Vec::new();
    };
    let Some(base) = wrapped_token(term, point) else {
        return Vec::new();
    };
    // 前後の行の、接している側のトークン。最大2行先まで（3行にまたがるパス）。
    let edge_token = |line: Line, from_start: bool| -> Option<WrappedToken> {
        if line < term.topmost_line() || line > term.bottommost_line() {
            return None;
        }
        let chars = row_chars(term, line);
        let blank = |c: &char| c.is_whitespace() || matches!(c, '\0' | '│' | '|');
        let col = if from_start {
            chars.iter().position(|c| !blank(c))?
        } else {
            chars.iter().rposition(|c| !blank(c))?
        };
        wrapped_token(term, Point::new(line, Column(col)))
    };

    let mut befores = vec![String::new()];
    let mut cur = base.at_line_start.then_some(base.first);
    let mut prefix = String::new();
    while let Some(line) = cur {
        if befores.len() > 2 {
            break;
        }
        let Some(prev) = edge_token(line - 1, false).filter(|t| t.at_line_end) else {
            break;
        };
        prefix = format!("{}{prefix}", prev.text);
        befores.push(prefix.clone());
        cur = prev.at_line_start.then_some(prev.first);
    }
    let mut afters = vec![String::new()];
    let mut cur = base.at_line_end.then_some(base.last);
    let mut suffix = String::new();
    while let Some(line) = cur {
        if afters.len() > 2 {
            break;
        }
        let Some(next) = edge_token(line + 1, true).filter(|t| t.at_line_start) else {
            break;
        };
        suffix.push_str(&next.text);
        afters.push(suffix.clone());
        cur = next.at_line_end.then_some(next.last);
    }

    let mut out = Vec::new();
    for b in befores.iter().rev() {
        for a in afters.iter().rev() {
            let joined = format!("{b}{}{a}", base.text);
            let joined = trim_link_punctuation(&joined).to_owned();
            if !joined.is_empty() && !out.contains(&joined) {
                out.push(joined);
            }
        }
    }
    out.sort_by_key(|s| std::cmp::Reverse(s.chars().count()));
    out
}

/// 1フレーム分の描画スナップショット。
#[derive(Clone)]
pub struct Snapshot {
    pub lines: Vec<TLine>,
    pub cursor: Option<TCursor>,
    pub images: Vec<PositionedImage>,
}

impl VtTerminal {
    pub fn url_at(&self, row: usize, col: usize) -> Option<String> {
        url_at(&self.term.lock().unwrap(), row, col)
    }

    pub fn path_candidates_at(&self, row: usize, col: usize) -> Vec<String> {
        path_candidates_at(&self.term.lock().unwrap(), row, col)
    }

    /// 現在の画面内容を既存描画形式に変換して取り出す。
    /// Treat rows exposed by an application scroll as painted once output has
    /// settled. A document's blank line may never be painted at all, and
    /// implicit wrapping at the bottom row shifts rows without updating them.
    pub(crate) fn settle_pending(&self) {
        self.scroll_trace.lock().unwrap().pending.clear();
    }

    pub(crate) fn copy_frame(&self) -> crate::tui_copy::Frame {
        use crate::tui_copy::{Frame, Row};
        let term = self.term.lock().unwrap();
        let rows = (0..term.screen_lines())
            .map(|r| {
                let row = &term.grid()[Line(r as i32)];
                let cells = (0..term.columns())
                    .map(|c| {
                        let cell = &row[Column(c)];
                        if cell
                            .flags
                            .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
                        {
                            String::new()
                        } else {
                            let mut text = if cell.c == '\0' {
                                " ".to_owned()
                            } else {
                                cell.c.to_string()
                            };
                            if let Some(extra) = cell.zerowidth() {
                                text.extend(extra.iter());
                            }
                            text
                        }
                    })
                    .collect();
                Row {
                    cells,
                    wrapped: row[Column(term.columns() - 1)]
                        .flags
                        .contains(Flags::WRAPLINE),
                }
            })
            .collect();
        Frame {
            scroll: self.scroll_trace.lock().unwrap().clone(),
            rows,
            alternate: term
                .mode()
                .contains(alacritty_terminal::term::TermMode::ALT_SCREEN),
        }
    }

    pub fn snapshot(&self) -> Snapshot {
        let term = self.term.lock().unwrap();
        let columns = term.columns();
        let screen_lines = term.screen_lines();

        // 空白セルで初期化した行バッファ
        let blank = TCell::head(' ', 1, GraphicAttribute::default());
        let mut rows: Vec<Vec<TCell>> = vec![vec![blank; columns]; screen_lines];

        // 履歴スクロール量。スクロール中、display_iter は履歴を「負の行番号」で
        // 返すため、表示行 = グリッド行 + display_offset で 0..screen_lines に直す。
        let display_offset = term.grid().display_offset() as i32;

        let content = term.renderable_content();

        for indexed in content.display_iter {
            let row = indexed.point.line.0 + display_offset; // 0..screen_lines に正規化
            let col = indexed.point.column.0;
            if row < 0 || row as usize >= screen_lines || col >= columns {
                continue;
            }
            let line = row;
            let cell = &indexed;

            // 全角・スペーサ
            if cell.flags.contains(Flags::WIDE_CHAR_SPACER)
                || cell.flags.contains(Flags::LEADING_WIDE_CHAR_SPACER)
            {
                rows[line as usize][col] = TCell::spacer(1);
                continue;
            }
            let width: u16 = if cell.flags.contains(Flags::WIDE_CHAR) {
                2
            } else {
                1
            };

            let bold: i8 = if cell.flags.contains(Flags::DIM) {
                -1
            } else if cell.flags.intersects(Flags::BOLD | Flags::BOLD_ITALIC) {
                1
            } else {
                0
            };

            let attr = GraphicAttribute {
                fg: map_color(cell.fg),
                bg: map_color(cell.bg),
                bold,
                inversed: cell.flags.contains(Flags::INVERSE),
                blinking: 0,
                concealed: cell.flags.contains(Flags::HIDDEN),
            };

            let ch = if cell.c == '\0' { ' ' } else { cell.c };
            rows[line as usize][col] = TCell::head(ch, width, attr);
        }

        // Sixel 画像の間引き：画面外・テキストで上書きされた・Alt画面切替で消す。
        let images = {
            use alacritty_terminal::term::TermMode;
            let alt = term.mode().contains(TermMode::ALT_SCREEN);
            let prev_alt = self.last_alt.swap(alt, Ordering::SeqCst);

            let (cell_w, cell_h) = {
                let ws = self.winsize.lock().unwrap();
                (
                    ws.cell_width.max(1) as usize,
                    ws.cell_height.max(1) as usize,
                )
            };

            let mut imgs = self.images.lock().unwrap();
            if alt != prev_alt {
                imgs.clear();
            }
            imgs.retain(|im| {
                if im.row < 0 || im.row as usize >= screen_lines {
                    return false;
                }
                let r0 = im.row as usize;
                let c0 = im.col.max(0) as usize;
                let nrows = (im.height as usize + cell_h - 1) / cell_h;
                let ncols = (im.width as usize + cell_w - 1) / cell_w;
                // 画像が覆うセルにテキストが書かれていたら（＝上書き）画像を捨てる
                for r in r0..(r0 + nrows).min(screen_lines) {
                    for c in c0..(c0 + ncols).min(columns) {
                        if rows[r][c].ch != ' ' {
                            return false;
                        }
                    }
                }
                true
            });
            imgs.clone()
        };

        let lines: Vec<TLine> = rows
            .into_iter()
            .map(|cells| TLine::from_cells(cells, false))
            .collect();

        // カーソル
        let rc = content.cursor;
        let cursor = match rc.shape {
            CursorShape::Hidden => None,
            shape => {
                let style = match shape {
                    CursorShape::Underline => CursorStyle::Underline,
                    CursorShape::Beam => CursorStyle::Bar,
                    _ => CursorStyle::Block,
                };
                // カーソルもスクロール量で正規化。履歴を遡って画面外に出たら隠す。
                let row = rc.point.line.0 + display_offset;
                if row < 0 || row as usize >= screen_lines {
                    None
                } else {
                    Some(TCursor::at(row as usize, rc.point.column.0, style))
                }
            }
        };

        Snapshot {
            lines,
            cursor,
            images,
        }
    }
}

/// alacritty の色を既存の Color へ変換する。
/// 標準16色・前景・背景は名前付きのまま（ユーザ設定パレットが効く）、
/// それ以外は RGB に解決する。
fn map_color(c: AColor) -> TColor {
    match c {
        AColor::Named(n) => match n {
            NamedColor::Foreground => TColor::Foreground,
            NamedColor::Background => TColor::Background,
            NamedColor::Black => TColor::Black,
            NamedColor::Red => TColor::Red,
            NamedColor::Green => TColor::Green,
            NamedColor::Yellow => TColor::Yellow,
            NamedColor::Blue => TColor::Blue,
            NamedColor::Magenta => TColor::Magenta,
            NamedColor::Cyan => TColor::Cyan,
            NamedColor::White => TColor::White,
            NamedColor::BrightBlack => TColor::BrightBlack,
            NamedColor::BrightRed => TColor::BrightRed,
            NamedColor::BrightGreen => TColor::BrightGreen,
            NamedColor::BrightYellow => TColor::BrightYellow,
            NamedColor::BrightBlue => TColor::BrightBlue,
            NamedColor::BrightMagenta => TColor::BrightMagenta,
            NamedColor::BrightCyan => TColor::BrightCyan,
            NamedColor::BrightWhite => TColor::BrightWhite,
            _ => TColor::Foreground,
        },
        AColor::Spec(rgb) => TColor::Rgb {
            rgba: rgba_u32(rgb.r, rgb.g, rgb.b),
        },
        AColor::Indexed(i) => match i {
            0 => TColor::Black,
            1 => TColor::Red,
            2 => TColor::Green,
            3 => TColor::Yellow,
            4 => TColor::Blue,
            5 => TColor::Magenta,
            6 => TColor::Cyan,
            7 => TColor::White,
            8 => TColor::BrightBlack,
            9 => TColor::BrightRed,
            10 => TColor::BrightGreen,
            11 => TColor::BrightYellow,
            12 => TColor::BrightBlue,
            13 => TColor::BrightMagenta,
            14 => TColor::BrightCyan,
            15 => TColor::BrightWhite,
            16..=231 => {
                // 6x6x6 カラーキューブ
                let i = i - 16;
                let to = |v: u8| -> u8 {
                    if v == 0 {
                        0
                    } else {
                        55 + 40 * v
                    }
                };
                let r = to((i / 36) % 6);
                let g = to((i / 6) % 6);
                let b = to(i % 6);
                TColor::Rgb {
                    rgba: rgba_u32(r, g, b),
                }
            }
            _ => {
                // グレースケール 232..=255
                let v = 8 + 10 * (i - 232);
                TColor::Rgb {
                    rgba: rgba_u32(v, v, v),
                }
            }
        },
    }
}

fn rgba_u32(r: u8, g: u8, b: u8) -> u32 {
    ((r as u32) << 24) | ((g as u32) << 16) | ((b as u32) << 8) | 0xff
}

fn pty_size(cols: usize, lines: usize, cell_w: u16, cell_h: u16) -> PtySize {
    PtySize {
        rows: lines as u16,
        cols: cols as u16,
        pixel_width: cols as u16 * cell_w,
        pixel_height: lines as u16 * cell_h,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alacritty_terminal::index::Side;
    use alacritty_terminal::index::{Column, Line};
    use alacritty_terminal::selection::SelectionType;
    use std::path::Path;

    /// 共有 Vec に書き出すテスト用 Writer。
    struct VecWriter(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for VecWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn dummy_writer() -> (SharedWriter, Arc<Mutex<Vec<u8>>>) {
        let buf = Arc::new(Mutex::new(Vec::<u8>::new()));
        let writer: SharedWriter = Arc::new(Mutex::new(Box::new(VecWriter(buf.clone()))));
        (writer, buf)
    }

    fn link_test_term(cols: usize, input: &str) -> Term<EventProxy> {
        let (writer, _) = dummy_writer();
        let proxy = EventProxy {
            writer,
            winsize: Arc::new(Mutex::new(window_size(cols, 4, 9, 18))),
            bell: Default::default(),
            title: Default::default(),
        };
        let mut term = Term::new(Config::default(), &GridSize { cols, lines: 4 }, proxy);
        let mut processor: Processor = Processor::new();
        processor.advance(&mut term, input.as_bytes());
        term
    }

    #[test]
    fn url_at_plain_mail_text_with_japanese_prefix() {
        let term = link_test_term(80, "本文 <https://example.com/path?q=1&lang=ja> 後続");
        assert_eq!(
            url_at(&term, 0, 6).as_deref(),
            Some("https://example.com/path?q=1&lang=ja")
        );
        assert_eq!(url_at(&term, 0, 3), None);
    }

    #[test]
    fn url_at_in_alternate_screen_with_app_mouse_mode() {
        let term = link_test_term(80, "\x1b[?1049h\x1b[?1000hhttps://example.com");
        assert_eq!(url_at(&term, 0, 5).as_deref(), Some("https://example.com"));
    }

    #[test]
    fn url_at_osc8_label_and_wide_character() {
        let term = link_test_term(
            40,
            "\x1b]8;;https://example.com/path\x1b\\日本語リンク\x1b]8;;\x1b\\ tail",
        );
        for col in 0..12 {
            assert_eq!(
                url_at(&term, 0, col).as_deref(),
                Some("https://example.com/path")
            );
        }
        assert_eq!(url_at(&term, 0, 13), None);
    }

    #[test]
    fn url_at_soft_wrapped_plain_url() {
        let term = link_test_term(16, "https://example.com/long/path");
        assert_eq!(
            url_at(&term, 0, 0).as_deref(),
            Some("https://example.com/long/path")
        );
        assert_eq!(
            url_at(&term, 1, 5).as_deref(),
            Some("https://example.com/long/path")
        );
    }

    #[test]
    fn url_at_does_not_join_hard_newlines() {
        let term = link_test_term(40, "https://example.com\r\n/unrelated");
        assert_eq!(url_at(&term, 0, 0).as_deref(), Some("https://example.com"));
        assert_eq!(url_at(&term, 1, 0), None);
    }

    #[test]
    fn url_at_uses_scrollback_and_rejects_outside_viewport() {
        let mut term = link_test_term(40, "https://example.com\r\n1\r\n2\r\n3\r\n4");
        term.scroll_display(alacritty_terminal::grid::Scroll::Top);
        assert_eq!(url_at(&term, 0, 5).as_deref(), Some("https://example.com"));
        assert_eq!(url_at(&term, 4, 0), None);
        assert_eq!(url_at(&term, 0, 40), None);
    }

    #[test]
    fn path_candidates_join_soft_wrap() {
        let term = link_test_term(16, "/home/u/work/report.html");
        assert_eq!(
            path_candidates_at(&term, 1, 2).first().map(String::as_str),
            Some("/home/u/work/report.html")
        );
    }

    #[test]
    fn path_candidates_join_hard_wrapped_tui_lines() {
        // Claude Code 風：枠線と字下げ付きで自前改行したパス。
        let term = link_test_term(
            30,
            "  見る: /home/u/work/tmp/\r\n  2026-10-18/out.html:12 │",
        );
        let from_top = path_candidates_at(&term, 0, 12);
        assert!(from_top.contains(&"/home/u/work/tmp/2026-10-18/out.html:12".to_owned()));
        assert!(from_top.contains(&"/home/u/work/tmp/".to_owned()));
        let from_bottom = path_candidates_at(&term, 1, 4);
        assert_eq!(
            from_bottom.first().map(String::as_str),
            Some("/home/u/work/tmp/2026-10-18/out.html:12")
        );
    }

    #[test]
    fn path_candidates_do_not_join_mid_line_tokens() {
        let term = link_test_term(40, "see a/b.txt here\r\nnext/line");
        assert_eq!(path_candidates_at(&term, 0, 5), vec!["a/b.txt".to_owned()]);
    }

    #[test]
    fn url_at_does_not_open_non_web_osc8_targets() {
        let term = link_test_term(40, "\x1b]8;;file:///tmp/example\x1b\\label\x1b]8;;\x1b\\");
        assert_eq!(url_at(&term, 0, 0), None);
    }

    fn render_split_input(input: &[u8], split: usize) -> String {
        let (writer, _buf) = dummy_writer();
        let winsize = Arc::new(Mutex::new(window_size(80, 24, 9, 18)));
        let proxy = EventProxy {
            writer,
            winsize,
            bell: Default::default(),
            title: Default::default(),
        };
        let mut term = Term::new(
            Config::default(),
            &GridSize {
                cols: 80,
                lines: 24,
            },
            proxy,
        );
        let mut processor: Processor = Processor::new();
        let mut splitter = SixelSplitter::default();

        for chunk in [&input[..split], &input[split..]] {
            for seg in splitter.feed(chunk) {
                if let Seg::Pass { bytes, .. } = seg {
                    processor.advance(&mut term, &bytes);
                }
            }
        }

        term.bounds_to_string(
            Point::new(Line(0), Column(0)),
            Point::new(Line(23), Column(79)),
        )
    }

    #[test]
    fn utf8_render_is_independent_of_read_boundary() {
        let cases: [&[u8]; 3] = [
            "件名：再利用メール".as_bytes(),
            "\x1b]7;file:///tmp\x07件名：再利用メール".as_bytes(),
            "\x1bPq#0;2;100;0;0~\x1b\\件名：再利用メール".as_bytes(),
        ];

        for input in cases {
            let unsplit = render_split_input(input, input.len());
            assert!(unsplit.contains("件名：再利用メール"));
            for split in 0..=input.len() {
                assert_eq!(
                    render_split_input(input, split),
                    unsplit,
                    "render changed at byte split {split}"
                );
            }
        }
    }

    fn diagnostic_modes() -> DiagnosticModes {
        DiagnosticModes {
            application_cursor: true,
            alternate_screen: false,
            mouse: true,
        }
    }

    #[test]
    fn utf8_diagnostic_carries_incomplete_prefix_without_reporting_content() {
        let mut diagnostic = Utf8Diagnostic::new(true);
        assert!(diagnostic
            .observe(&[0xe6, 0x97], diagnostic_modes())
            .is_empty());
        assert!(diagnostic.observe(&[0xa5], diagnostic_modes()).is_empty());
        assert!(diagnostic.finish().is_empty());
        assert_eq!(diagnostic.invalid_count, 0);
        assert_eq!(diagnostic.incomplete_count, 0);
    }

    #[test]
    fn utf8_diagnostic_issue_contains_position_and_modes_but_no_bytes() {
        let mut diagnostic = Utf8Diagnostic::new(true);
        let issues = diagnostic.observe(&[0xff], diagnostic_modes());
        assert_eq!(issues[0].offset, 0);
        assert_eq!(issues[0].modes, diagnostic_modes());
        assert!(!format!("{issues:?}").contains("ff"));
    }

    #[test]
    fn utf8_diagnostic_reports_truncated_prefix_only_at_eof() {
        let mut diagnostic = Utf8Diagnostic::new(true);
        assert!(diagnostic
            .observe(&[0xe6, 0x97], diagnostic_modes())
            .is_empty());

        let issues = diagnostic.finish();
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].offset, 0);
        assert_eq!(issues[0].modes, diagnostic_modes());
        assert_eq!(diagnostic.invalid_count, 0);
        assert_eq!(diagnostic.incomplete_count, 1);
    }

    fn run_diagnostic_pipeline(chunks: &[&[u8]]) -> Vec<Utf8Issue> {
        let (writer, _buf) = dummy_writer();
        let winsize = Arc::new(Mutex::new(window_size(80, 24, 9, 18)));
        let proxy = EventProxy {
            writer,
            winsize,
            bell: Default::default(),
            title: Default::default(),
        };
        let term = Arc::new(Mutex::new(Term::new(
            Config::default(),
            &GridSize {
                cols: 80,
                lines: 24,
            },
            proxy,
        )));
        let mut processor: Processor = Processor::new();
        let mut splitter = SixelSplitter::default();
        let mut diagnostic = Utf8Diagnostic::new(true);
        let mut issues = Vec::new();

        for chunk in chunks {
            for seg in splitter.feed(chunk) {
                issues.extend(advance_pass_or_finish_boundary(
                    &seg,
                    &mut processor,
                    &term,
                    &mut diagnostic,
                ));
            }
        }
        issues.extend(diagnostic.finish());
        issues
    }

    #[test]
    fn utf8_prefix_interrupted_by_sixel_is_not_joined() {
        let input = b"\xe6\x97\x1bPq~\x1b\\\xa5";
        let issues = run_diagnostic_pipeline(&[input]);
        assert_eq!(issues.len(), 2);
        assert_eq!(issues[0].offset, 0);
        assert_eq!(issues[1].offset, 8);

        for split in 0..=input.len() {
            assert_eq!(
                run_diagnostic_pipeline(&[&input[..split], &input[split..]]),
                issues,
                "Sixel interruption changed at byte split {split}"
            );
        }
    }

    #[test]
    fn utf8_issue_offsets_include_intercepted_osc_and_sixel_bytes() {
        let cases: [(&[u8], u64); 2] = [
            (b"\x1b]7;file:///tmp\x07\xff", 16),
            (b"\x1bPq~\x1b\\\xff", 6),
        ];

        for (input, expected_offset) in cases {
            let issues = run_diagnostic_pipeline(&[input]);
            assert_eq!(issues.len(), 1);
            assert_eq!(issues[0].offset, expected_offset);
            for split in 0..=input.len() {
                assert_eq!(
                    run_diagnostic_pipeline(&[&input[..split], &input[split..]]),
                    issues,
                    "source offset changed at byte split {split}"
                );
            }
        }
    }

    #[test]
    fn utf8_issue_modes_follow_preceding_controls_independent_of_chunking() {
        let input = b"\x1b[?1h\xff\x1b[?1l\xff";
        let unsplit = run_diagnostic_pipeline(&[input]);
        assert_eq!(unsplit.len(), 2);
        assert!(unsplit[0].modes.application_cursor);
        assert!(!unsplit[1].modes.application_cursor);

        for split in 0..=input.len() {
            assert_eq!(
                run_diagnostic_pipeline(&[&input[..split], &input[split..]]),
                unsplit,
                "diagnostic mode changed at byte split {split}"
            );
        }
    }

    /// 入れないフォルダ（権限なし）で起動しても panic せずホームで起動する。
    /// 別ユーザーのフォルダにいるペインを分割すると、以前はここで落ちていた。
    #[cfg(unix)]
    #[test]
    fn spawn_in_inaccessible_cwd_falls_back_instead_of_panicking() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("gototerm-noaccess-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o000)).unwrap();
        // root では権限が効かないので検証にならない
        let blocked = std::fs::read_dir(&dir).is_err();

        let command = vec!["sh".to_owned(), "-c".to_owned(), "exit 0".to_owned()];
        let result = std::panic::catch_unwind(|| {
            VtTerminal::new(20, 4, 9, 18, &dir, Some(&command));
        });

        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::remove_dir(&dir).unwrap();
        if blocked {
            assert!(result.is_ok(), "spawn in inaccessible cwd panicked");
        }
    }

    #[test]
    fn app_cursor_mode_tracks_decset() {
        let command = vec!["sh".to_owned(), "-c".to_owned(), "exit 0".to_owned()];
        let terminal = VtTerminal::new(80, 24, 9, 18, Path::new("."), Some(&command));
        let mut processor: Processor = Processor::new();

        processor.advance(&mut *terminal.term.lock().unwrap(), b"\x1b[?1h");
        assert!(terminal.application_cursor_mode());

        processor.advance(&mut *terminal.term.lock().unwrap(), b"\x1b[?1l");
        assert!(!terminal.application_cursor_mode());
    }

    #[test]
    fn selection_text_does_not_depend_on_display_offset() {
        let command = vec!["sh".to_owned(), "-c".to_owned(), "exit 0".to_owned()];
        let terminal = VtTerminal::new(10, 4, 9, 18, Path::new("."), Some(&command));
        let mut processor: Processor = Processor::new();

        let mut data = Vec::new();
        for line in 0..8 {
            data.extend_from_slice(format!("L{line}\r\n").as_bytes());
        }
        processor.advance(&mut *terminal.term.lock().unwrap(), &data);

        let selection = GridSelection {
            start: Point::new(Line(0), Column(0)),
            end: Point::new(Line(0), Column(1)),
            block: false,
        };
        let before = terminal.selection_text(selection);
        assert_eq!(before, "L5");

        terminal.scroll(3);
        let after = terminal.selection_text(selection);
        assert_eq!(after, before);
    }

    #[test]
    #[ignore = "requires Vim; set GOTOTERM_TEST_VIM to an isolated executable"]
    fn live_vim_copy_preserves_scrolled_lines() {
        let program = std::env::var("GOTOTERM_TEST_VIM").unwrap_or("vim".into());
        live_reader_copy_test("vim", |file, _| {
            vec![
                program,
                "-Nu".into(),
                "NONE".into(),
                "-n".into(),
                "-i".into(),
                "NONE".into(),
                "+set noshowmode ruler laststatus=0 scrolloff=0 scrolljump=1".into(),
                "+normal! 5G".into(),
                file.into(),
            ]
        });
    }

    #[test]
    #[ignore = "requires Vim; also run on Windows ConPTY with GOTOTERM_TEST_VIM"]
    fn live_vim_substitution_preserves_utf8_display_and_file() {
        use std::time::{Duration, Instant};
        let dir = std::env::temp_dir().join(format!("gototerm-vim-replace-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("body.txt");
        let original = (1..=5)
            .map(|n| format!("* 日本語{n:03}\n"))
            .collect::<String>();
        let expected = original.replace("* ", "  ");
        std::fs::write(&file, &original).unwrap();
        let command = vec![
            std::env::var("GOTOTERM_TEST_VIM").unwrap_or("vim".into()),
            "-N".into(),
            "-u".into(),
            "NONE".into(),
            "-i".into(),
            "NONE".into(),
            "-n".into(),
            "+set noshowmode noruler laststatus=0".into(),
            file.to_string_lossy().into_owned(),
        ];
        let mut terminal = VtTerminal::new(60, 12, 9, 18, &dir, Some(&command));
        let wait_body = |expected: &str| {
            let start = Instant::now();
            loop {
                let frame = terminal.copy_frame();
                if expected
                    .lines()
                    .enumerate()
                    .all(|(i, s)| frame.rows[i].cells.concat().trim_end() == s)
                {
                    return;
                }
                assert!(
                    start.elapsed() < Duration::from_secs(10),
                    "Vim body did not match synthetic expected text: {:?}",
                    frame
                        .rows
                        .iter()
                        .take(5)
                        .map(|r| r.cells.concat())
                        .collect::<Vec<_>>()
                );
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        wait_body(&original);
        // Exercise entry/exit before editing, without using user configuration.
        terminal.toggle_copy_mode();
        terminal.toggle_copy_mode();
        terminal.write(b":%s/* /  /g\r");
        wait_body(&expected);
        terminal.write(b":wq\r");
        let started = Instant::now();
        while !terminal.has_exited() {
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "Vim did not exit after saving"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(
            std::fs::read_to_string(&file)
                .unwrap()
                .replace("\r\n", "\n"),
            expected
        );
        terminal.kill();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn copy_scroll_waits_for_exposed_rows_to_be_painted() {
        use crate::tui_copy::TuiCopy;
        let mut term = link_test_term(12, "");
        term.resize(GridSize { cols: 12, lines: 7 });
        let mut parser = Processor::new();
        let frame = |term: &Term<EventProxy>, parser: &Processor| crate::tui_copy::Frame {
            alternate: true,
            scroll: parser.trace.lock().unwrap().clone(),
            rows: (0..7)
                .map(|r| crate::tui_copy::Row {
                    cells: (0..12)
                        .map(|c| term.grid()[Line(r)][Column(c)].c.to_string())
                        .collect(),
                    wrapped: false,
                })
                .collect(),
        };
        let feed = |parser: &mut Processor, term: &mut Term<EventProxy>, bytes: &[u8]| {
            parser.advance(term, bytes)
        };
        feed(
            &mut parser,
            &mut term,
            b"\x1b[?1049h\x1b[2J\x1b[HA\r\nB\r\nC\r\nD\r\nE\r\nF\r\n:",
        );
        let mut copy = TuiCopy::new(frame(&term, &parser), 0, 0, 100);
        copy.select(SelectionType::Lines);
        copy.move_cursor(5, 0);
        // A split CSI must be tracked exactly once, before any exposed text arrives.
        feed(&mut parser, &mut term, b"\x1b[1;6r\x1b[H\x1b[3");
        feed(&mut parser, &mut term, b"M");
        let partial = frame(&term, &parser);
        assert!(copy.awaiting_paint(&partial));
        assert_eq!(copy.text().as_deref(), Some("A\nB\nC\nD\nE\nF"));
        feed(&mut parser, &mut term, b"\x1b[4;1HG\r\nH\r\n\x1b[K");
        let complete = frame(&term, &parser);
        assert!(!copy.awaiting_paint(&complete));
        assert!(copy.observe_scroll(complete, true), "{:?}", copy.stopped);
        assert_eq!(copy.text().as_deref(), Some("A\nB\nC\nD\nE\nF\nG\nH\n"));
        feed(&mut parser, &mut term, b"\x1b[r\x1b[7;1H\x1b[K");
        let before = frame(&term, &parser);
        feed(&mut parser, &mut term, b"\x1b[J\x1b[3J");
        let after = frame(&term, &parser);
        assert_eq!(
            before.scroll.serial, after.scroll.serial,
            "non-body cleanup must not invalidate copying"
        );
        assert_eq!(before.rows, after.rows);
    }

    /// Windows の実機テストは同梱 ConPTY（テスト実行ファイルの隣に置く）が前提。
    /// 無いと OS の ConPTY がスクロールを描き直しに変え、原因の分かりにくい失敗になる。
    fn require_bundled_conpty() {
        #[cfg(windows)]
        {
            let exe = std::env::current_exe().unwrap();
            let dir = exe.parent().unwrap();
            for name in ["conpty.dll", "OpenConsole.exe"] {
                assert!(
                    dir.join(name).is_file(),
                    "{name} not found next to {}; OS ConPTY would replace scrolling with redraws",
                    exe.display()
                );
            }
        }
    }

    fn verify_nvim_copy_with_mouse_scroll(
        relative_numbers: bool,
        height: usize,
        steps: usize,
        number_width: usize,
        ruler: bool,
    ) {
        use crate::tui_copy::TuiCopy;
        use std::time::{Duration, Instant};
        require_bundled_conpty();
        let dir = std::env::temp_dir().join(format!(
            "gototerm-nvim-copy-{}-{relative_numbers}-{height}-{number_width}-{ruler}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("body.txt");
        let body = (1..=40)
            .flat_map(|n| {
                [
                    format!("fn item{n:03}() {{ // 日本語"),
                    "}".into(),
                    String::new(),
                ]
            })
            .collect::<Vec<_>>();
        std::fs::write(&file, body.join("\n") + "\n").unwrap();
        let mut command = vec![
            std::env::var("GOTOTERM_TEST_NVIM").unwrap_or("nvim".into()),
            "--clean".into(),
            "-n".into(),
            "-i".into(),
            "NONE".into(),
            file.to_string_lossy().into_owned(),
        ];
        if relative_numbers {
            command.extend([
                "-c".into(),
                format!(
                    "set number relativenumber mouse=a numberwidth={number_width} {}",
                    if ruler { "ruler" } else { "noruler" }
                ),
            ]);
        }
        let mut terminal = VtTerminal::new(80, height, 9, 18, &dir, Some(&command));
        let wait = |first: &str| {
            let start = Instant::now();
            loop {
                let frame = terminal.copy_frame();
                if frame.rows[0].cells.concat().contains(first)
                    && terminal.mouse_mode()
                    && terminal.sgr_mouse()
                {
                    std::thread::sleep(Duration::from_millis(150));
                    return terminal.copy_frame();
                }
                assert!(
                    start.elapsed() < Duration::from_secs(5),
                    "nvim did not reach {first}"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        let first = wait(&body[0]);
        assert!(terminal.mouse_mode() && terminal.sgr_mouse());
        terminal.toggle_copy_mode();
        let mut copy = TuiCopy::new(first, 0, 0, 1000);
        copy.trust_nvim(terminal.foreground_is_nvim());
        copy.select(SelectionType::Lines);
        for step in 1..=steps {
            terminal.write(b"\x1b[<65;1;1M");
            let next = wait(&body[step * 3]);
            assert!(
                copy.observe_scroll(next.clone(), true),
                "{:?} step={} old_trace={:?} new_trace={:?} old_rows={:?} new_rows={:?}",
                copy.stopped,
                step,
                copy.frame.scroll,
                next.scroll,
                copy.frame
                    .rows
                    .iter()
                    .map(|r| r.cells.concat())
                    .collect::<Vec<_>>(),
                next.rows
                    .iter()
                    .map(|r| r.cells.concat())
                    .collect::<Vec<_>>()
            );
            assert_eq!(copy.text().unwrap(), body[..=step * 3].join("\n"));
        }
        for step in (steps.saturating_sub(3)..steps).rev() {
            terminal.write(b"\x1b[<64;1;1M");
            assert!(
                copy.observe_scroll(wait(&body[step * 3]), false),
                "{:?}",
                copy.stopped
            );
            assert_eq!(copy.text().unwrap(), body[..=step * 3].join("\n"));
        }
        terminal.kill();
        let killed = Instant::now();
        while !terminal.has_exited() {
            assert!(
                killed.elapsed() < Duration::from_secs(3),
                "nvim did not terminate"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    #[ignore = "requires nvim; verifies its default three-line mouse scrolling"]
    fn live_nvim_copy_from_one_line_survives_default_mouse_scroll() {
        verify_nvim_copy_with_mouse_scroll(false, 24, 8, 4, true);
    }

    #[test]
    #[ignore = "requires nvim; verifies changing relative line numbers"]
    fn live_nvim_copy_with_relative_numbers_preserves_body() {
        verify_nvim_copy_with_mouse_scroll(true, 24, 8, 4, true);
    }

    #[test]
    #[ignore = "requires nvim; verifies a two-row overlap in a short pane"]
    fn live_nvim_copy_with_relative_numbers_in_short_pane() {
        verify_nvim_copy_with_mouse_scroll(true, 7, 1, 4, true);
    }

    #[test]
    #[ignore = "requires nvim; verifies a wider relative-number gutter"]
    fn live_nvim_copy_with_wide_relative_numbers() {
        verify_nvim_copy_with_mouse_scroll(true, 24, 2, 12, true);
    }

    #[test]
    #[ignore = "requires nvim; verifies no default ruler"]
    fn live_nvim_copy_with_relative_numbers_without_ruler() {
        verify_nvim_copy_with_mouse_scroll(true, 24, 2, 4, false);
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires bash and nvim; verifies foreground app recognition"]
    fn shell_launched_nvim_is_identified_for_copy() {
        use std::time::{Duration, Instant};
        let dir =
            std::env::temp_dir().join(format!("gototerm-nvim-process-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let command = vec!["bash".into(), "--noprofile".into(), "--norc".into()];
        let mut terminal = VtTerminal::new(80, 24, 9, 18, &dir, Some(&command));
        assert!(!terminal.foreground_is_nvim());
        terminal.write(b"nvim --clean -n -i NONE\r");
        let start = Instant::now();
        while !terminal.foreground_is_nvim() {
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "nvim was not identified"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        terminal.kill();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    #[ignore = "requires nvim; verifies blank number columns on wrapped rows"]
    fn live_nvim_copy_with_relative_numbers_and_wrapped_rows() {
        use crate::tui_copy::TuiCopy;
        use std::time::{Duration, Instant};
        require_bundled_conpty();
        let dir = std::env::temp_dir().join(format!("gototerm-nvim-wrap-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("body.txt");
        std::fs::write(
            &file,
            (1..=30)
                .map(|n| format!("item{n:03} {}\n", "abcdef ".repeat(15)))
                .collect::<String>(),
        )
        .unwrap();
        let command = vec![
            std::env::var("GOTOTERM_TEST_NVIM").unwrap_or("nvim".into()),
            "--clean".into(),
            "-n".into(),
            "-i".into(),
            "NONE".into(),
            file.to_string_lossy().into_owned(),
            "-c".into(),
            "set number relativenumber wrap mouse=a".into(),
        ];
        let mut terminal = VtTerminal::new(80, 24, 9, 18, &dir, Some(&command));
        let start = Instant::now();
        while !terminal.mouse_mode() || !terminal.sgr_mouse() {
            assert!(start.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(20));
        }
        std::thread::sleep(Duration::from_millis(150));
        let first = terminal.copy_frame();
        let mut copy = TuiCopy::new(first.clone(), 0, 0, 1000);
        copy.select(SelectionType::Lines);
        terminal.write(b"\x1b[<65;1;1M");
        let start = Instant::now();
        let next = loop {
            let frame = terminal.copy_frame();
            if frame.scroll.serial > first.scroll.serial && frame.scroll.pending.is_empty() {
                std::thread::sleep(Duration::from_millis(150));
                break terminal.copy_frame();
            }
            assert!(start.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(20));
        };
        assert!(
            copy.observe_scroll(next.clone(), true),
            "{:?} old={:?} new={:?}",
            copy.stopped,
            first
                .rows
                .iter()
                .map(|r| r.cells.concat())
                .collect::<Vec<_>>(),
            next.rows
                .iter()
                .map(|r| r.cells.concat())
                .collect::<Vec<_>>()
        );
        assert!(copy.text().unwrap().contains("item001"));
        terminal.kill();
        let killed = Instant::now();
        while !terminal.has_exited() {
            assert!(killed.elapsed() < Duration::from_secs(3));
            std::thread::sleep(Duration::from_millis(20));
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "requires mutt; uses a synthetic local mailbox, no personal email"]
    fn live_mutt_copy_preserves_scrolled_email() {
        let program = std::env::var("GOTOTERM_TEST_MUTT").unwrap_or("mutt".into());
        live_reader_copy_test("mutt", |file, dir| {
            let body = std::fs::read_to_string(&file).unwrap();
            std::fs::write(&file,format!("From sender@example.invalid Wed Oct  7 00:00:00 2026\nFrom: Test <sender@example.invalid>\nTo: reader@example.invalid\nSubject: Synthetic copy test\nDate: Wed, 7 Oct 2026 00:00:00 +0000\nContent-Type: text/plain; charset=utf-8\n\n{body}\n")).unwrap();
            let config = dir.join("muttrc");
            std::fs::write(&config,format!("set folder=\"{}\"\nset mbox=\"{}/mbox\"\nset history=0\nset history_file=\"/dev/null\"\nset pager_context=0\nset pager_stop=yes\nset pager_index_lines=0\nset sort=mailbox-order\n",dir.display(),dir.display())).unwrap();
            vec![
                program,
                "-n".into(),
                "-F".into(),
                config.to_string_lossy().into_owned(),
                "-R".into(),
                "-f".into(),
                file.into(),
            ]
        });
    }

    fn live_reader_copy_test(name: &str, command: impl FnOnce(String, &Path) -> Vec<String>) {
        use crate::tui_copy::TuiCopy;
        use std::time::{Duration, Instant};
        let dir = std::env::temp_dir().join(format!("gototerm-live-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("body.txt");
        std::fs::write(
            &file,
            (1..=80).map(|n| format!("ROW{n:03}\n")).collect::<String>(),
        )
        .unwrap();
        let command = command(file.to_string_lossy().into_owned(), &dir);
        let mut terminal = VtTerminal::new(
            80,
            if name == "mutt" { 24 } else { 12 },
            9,
            18,
            &dir,
            Some(&command),
        );
        let visible = |f: &crate::tui_copy::Frame| {
            f.rows
                .iter()
                .enumerate()
                .filter_map(|(i, r)| {
                    let line = r.cells.concat();
                    let line = line.trim();
                    line.strip_prefix("ROW")
                        .and_then(|v| v.parse::<usize>().ok())
                        .map(|n| (i, n))
                })
                .collect::<Vec<_>>()
        };
        if name == "mutt" {
            std::thread::sleep(Duration::from_millis(700));
            terminal.write(b"\r");
        }
        // 決め打ちの待ち時間だと、CI（特に Windows の ConPTY）でエディタの起動が
        // 遅れたときに空の画面を判定して落ちる。本文が出るまで待つ。
        let started = Instant::now();
        let mut frame = terminal.copy_frame();
        while visible(&frame).is_empty() && started.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(100));
            frame = terminal.copy_frame();
        }
        // 最初の行が見えた直後は描き途中のことがあるので、少しだけ落ち着かせる。
        std::thread::sleep(Duration::from_millis(200));
        frame = terminal.copy_frame();
        let rows = visible(&frame);
        assert!(
            !rows.is_empty(),
            "{name} did not display the fixture: {:?}",
            frame
                .rows
                .iter()
                .map(|r| r.cells.concat())
                .collect::<Vec<_>>()
        );
        assert_eq!(rows[0].1, 1);
        let first = rows[0].0;
        let last = rows.last().unwrap().0;
        let mut max = rows.last().unwrap().1;
        terminal.toggle_copy_mode();
        let mut copy = TuiCopy::new(frame, first, 0, 1000);
        copy.select(SelectionType::Lines);
        copy.move_cursor(last, 0);
        for _ in 0..12 {
            terminal.write(if name == "mutt" {
                b"\r"
            } else {
                crate::input::cursor_key_sequence(
                    crate::input::CursorKey::Down,
                    terminal.application_cursor_mode(),
                )
            });
            let start = Instant::now();
            let mut retries = 0;
            let mut retry_at = Instant::now();
            let frame = loop {
                let f = terminal.copy_frame();
                if name == "vim" && retry_at.elapsed() > Duration::from_millis(160) && retries < 12
                {
                    terminal.write(crate::input::cursor_key_sequence(
                        crate::input::CursorKey::Down,
                        terminal.application_cursor_mode(),
                    ));
                    retries += 1;
                    retry_at = Instant::now();
                }
                if visible(&f).last().is_some_and(|(_, n)| *n == max + 1) {
                    std::thread::sleep(Duration::from_millis(150));
                    break terminal.copy_frame();
                }
                assert!(
                    start.elapsed() < Duration::from_secs(3),
                    "{name} did not scroll beyond ROW{max:03}; cursor_mode={}, labels={:?}, status={:?}",terminal.application_cursor_mode(),visible(&f),f.rows.iter().rev().take(2).map(|r|r.cells.concat()).collect::<Vec<_>>()
                );
                std::thread::sleep(Duration::from_millis(10));
            };
            assert!(
                copy.observe_scroll(frame, true),
                "{name}: {:?}",
                copy.stopped
            );
            max += 1;
            assert_eq!(
                copy.text().unwrap(),
                (1..=max)
                    .map(|n| format!("ROW{n:03}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            );
        }
        terminal.kill();
        let killed = Instant::now();
        while !terminal.has_exited() {
            assert!(
                killed.elapsed() < Duration::from_secs(3),
                "{name} did not terminate"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "requires the less executable; run explicitly for live PTY verification"]
    fn live_less_copy_crosses_multiple_screens_and_returns() {
        use crate::tui_copy::TuiCopy;
        use std::time::{Duration, Instant};
        let dir = std::env::temp_dir().join(format!("gototerm-less-copy-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("test.txt");
        std::fs::write(
            &file,
            (1..=80).map(|n| format!("ROW{n:03}\n")).collect::<String>(),
        )
        .unwrap();
        let command = vec![
            "less".into(),
            "-+F".into(),
            "-+X".into(),
            file.to_string_lossy().into_owned(),
        ];
        let mut terminal = VtTerminal::new(40, 8, 9, 18, &dir, Some(&command));
        let wait = |expected: &str| {
            let start = Instant::now();
            loop {
                let frame = terminal.copy_frame();
                if frame.rows[0].cells.concat().trim() == expected {
                    std::thread::sleep(Duration::from_millis(150));
                    return terminal.copy_frame();
                }
                assert!(
                    start.elapsed() < Duration::from_secs(4),
                    "less did not reach {expected}"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        let frame = wait("ROW001");
        assert!(frame.alternate);
        terminal.toggle_copy_mode();
        let mut copy = TuiCopy::new(frame, 0, 0, 1000);
        copy.select(SelectionType::Lines);
        copy.move_cursor(6, 0);
        for n in 2..=74 {
            terminal.write(crate::input::cursor_key_sequence(
                crate::input::CursorKey::Down,
                terminal.application_cursor_mode(),
            ));
            let next = wait(&format!("ROW{n:03}"));
            assert!(
                copy.observe(next.clone()),
                "{:?} old={:?} new={:?}",
                copy.stopped,
                copy.frame.scroll,
                next.scroll
            );
        }
        assert_eq!(
            copy.text().unwrap(),
            (1..=80)
                .map(|n| format!("ROW{n:03}"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        // Attempt to scroll past EOF, then reverse direction. The footer may
        // change at EOF, but this must not permanently stop the capture.
        for _ in 0..3 {
            terminal.write(crate::input::cursor_key_sequence(
                crate::input::CursorKey::Down,
                terminal.application_cursor_mode(),
            ));
            std::thread::sleep(Duration::from_millis(160));
            assert!(
                copy.observe_scroll(terminal.copy_frame(), true),
                "{:?}",
                copy.stopped
            );
        }
        for n in (71..=73).rev() {
            terminal.write(crate::input::cursor_key_sequence(
                crate::input::CursorKey::Up,
                terminal.application_cursor_mode(),
            ));
            assert!(
                copy.observe(wait(&format!("ROW{n:03}"))),
                "{:?}",
                copy.stopped
            );
        }
        assert_eq!(
            copy.text().unwrap(),
            (1..=77)
                .map(|n| format!("ROW{n:03}"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        terminal.kill();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn copy_frame_uses_live_cells_with_wide_spacers_and_wraps() {
        let command = vec!["sh".into(), "-c".into(), "exit 0".into()];
        let terminal = VtTerminal::new(4, 3, 9, 18, Path::new("."), Some(&command));
        let mut parser: Processor = Processor::new();
        parser.advance(
            &mut *terminal.term.lock().unwrap(),
            "\x1b[?1049h日本語".as_bytes(),
        );
        let f = terminal.copy_frame();
        assert!(f.alternate);
        assert_eq!(f.rows[0].cells, vec!["日", "", "本", ""]);
        assert!(f.rows[0].wrapped);
        assert_eq!(f.rows[1].cells[0], "語");
    }
    #[test]
    fn copy_mode_search_finds_history_text_and_repeats() {
        let command = vec!["sh".into(), "-c".into(), "exit 0".into()];
        let terminal = VtTerminal::new(20, 4, 9, 18, Path::new("."), Some(&command));
        let mut processor: Processor = Processor::new();
        for line in ["エラー a.c", "ok", "x.y エラー", "ok", "ok", "ok", "ok"] {
            processor.advance(
                &mut *terminal.term.lock().unwrap(),
                format!("{line}\r\n").as_bytes(),
            );
        }
        terminal.toggle_copy_mode();
        // 下から上へ：新しい方の「エラー」が先に見つかる
        assert!(terminal.copy_mode_search("エラー", false, false));
        assert_eq!(terminal.tracked_selection_text().unwrap().1, "エラー");
        let first = terminal.term.lock().unwrap().vi_mode_cursor.point;
        assert!(terminal.copy_mode_search("エラー", false, true));
        let second = terminal.term.lock().unwrap().vi_mode_cursor.point;
        assert!(second.line < first.line);
        // 記号は正規表現ではなく文字として探す
        assert!(terminal.copy_mode_search("x.y", false, false));
        assert!(!terminal.copy_mode_search("a+c", false, false));
        assert!(!terminal.copy_mode_search("存在しない", true, false));
    }

    #[test]
    fn copy_mode_selection_crosses_scrollback_without_moving_anchor() {
        let command = vec!["sh".into(), "-c".into(), "exit 0".into()];
        let terminal = VtTerminal::new(10, 4, 9, 18, Path::new("."), Some(&command));
        let mut processor: Processor = Processor::new();
        for n in 0..10 {
            processor.advance(
                &mut *terminal.term.lock().unwrap(),
                format!("L{n}\r\n").as_bytes(),
            );
        }
        terminal.toggle_copy_mode();
        terminal.copy_mode_edge(true);
        terminal.copy_mode_select(SelectionType::Lines);
        for _ in 0..7 {
            terminal.copy_mode_motion(alacritty_terminal::vi_mode::ViMotion::Down);
        }
        assert_eq!(
            terminal.tracked_selection_text().unwrap().1,
            "L0\nL1\nL2\nL3\nL4\nL5\nL6\nL7"
        );
        terminal.scroll(2);
        assert_eq!(
            terminal.tracked_selection_text().unwrap().1,
            "L0\nL1\nL2\nL3\nL4\nL5\nL6\nL7"
        );
        terminal.toggle_copy_mode();
        assert!(!terminal.copy_mode_active());
    }

    #[test]
    fn copy_mode_wide_characters_and_new_output_preserve_selected_text() {
        use alacritty_terminal::vi_mode::ViMotion;
        let command = vec!["sh".into(), "-c".into(), "exit 0".into()];
        let terminal = VtTerminal::new(10, 4, 9, 18, Path::new("."), Some(&command));
        let mut processor: Processor = Processor::new();
        processor.advance(
            &mut *terminal.term.lock().unwrap(),
            "日本語\r\nsecond\r\nthird\r\nfourth".as_bytes(),
        );
        terminal.toggle_copy_mode();
        terminal.copy_mode_edge(true);
        terminal.copy_mode_motion(ViMotion::First);
        terminal.copy_mode_select(SelectionType::Simple);
        assert_eq!(terminal.tracked_selection_text().unwrap().1, "日");
        terminal.copy_mode_motion(ViMotion::Right);
        assert_eq!(terminal.tracked_selection_text().unwrap().1, "日本");
        advance_pass(
            &mut processor,
            &mut terminal.term.lock().unwrap(),
            0,
            b"\r\nmore\r\noutput",
            &mut Utf8Diagnostic::new(false),
        );
        assert_eq!(terminal.tracked_selection_text().unwrap().1, "日本");
        terminal.copy_mode_motion(ViMotion::Right);
        assert_eq!(terminal.tracked_selection_text().unwrap().1, "日本語");
        terminal.copy_mode_select(SelectionType::Block);
        terminal.copy_mode_motion(ViMotion::Left);
        terminal.copy_mode_motion(ViMotion::Down);
        let selection = terminal.tracked_selection_text().unwrap();
        assert!(selection.0.block);
        assert_eq!(selection.1, "本語\non");
    }

    #[test]
    fn copy_cursor_tracks_output_with_full_history_before_selection() {
        use alacritty_terminal::vi_mode::ViMotion;
        let command = vec!["sh".into(), "-c".into(), "exit 0".into()];
        let terminal = VtTerminal::new(10, 4, 9, 18, Path::new("."), Some(&command));
        let mut processor: Processor = Processor::new();
        terminal.term.lock().unwrap().set_options(Config {
            scrolling_history: 2,
            ..Config::default()
        });
        processor.advance(
            &mut *terminal.term.lock().unwrap(),
            b"one\r\ntwo\r\nthree\r\nfour\r\nfive\r\nsix",
        );
        assert_eq!(terminal.term.lock().unwrap().history_size(), 2);
        terminal.toggle_copy_mode();
        terminal.copy_mode_motion(ViMotion::High);
        advance_pass(
            &mut processor,
            &mut terminal.term.lock().unwrap(),
            0,
            b"\r\nseven",
            &mut Utf8Diagnostic::new(false),
        );
        assert!(terminal.grid_selection().is_none());
        terminal.copy_mode_select(SelectionType::Lines);
        assert_eq!(terminal.tracked_selection_text().unwrap().1, "three");
        assert_eq!(
            terminal.term.lock().unwrap().vi_mode_cursor.point.line,
            Line(-1)
        );
    }

    #[test]
    fn block_selection_text_keeps_columns_per_line() {
        let command = vec!["sh".to_owned(), "-c".to_owned(), "exit 0".to_owned()];
        let terminal = VtTerminal::new(10, 4, 9, 18, Path::new("."), Some(&command));
        let mut processor: Processor = Processor::new();

        let mut data = Vec::new();
        for line in 0..8 {
            data.extend_from_slice(format!("R{line}abcd\r\n").as_bytes());
        }
        processor.advance(&mut *terminal.term.lock().unwrap(), &data);

        let selection = GridSelection {
            start: Point::new(Line(1), Column(4)),
            end: Point::new(Line(0), Column(2)),
            block: true,
        };
        assert_eq!(terminal.selection_text(selection), "abc\nabc");
    }

    #[test]
    fn selection_tracks_grid_rotation_after_additional_output() {
        let command = vec!["sh".to_owned(), "-c".to_owned(), "exit 0".to_owned()];
        let terminal = VtTerminal::new(10, 4, 9, 18, Path::new("."), Some(&command));
        let mut processor: Processor = Processor::new();
        let mut data = Vec::new();
        for line in 0..8 {
            data.extend_from_slice(format!("L{line}\r\n").as_bytes());
        }
        processor.advance(&mut *terminal.term.lock().unwrap(), &data);

        terminal.start_selection(
            SelectionType::Simple,
            Point::new(Line(0), Column(0)),
            Side::Left,
        );
        terminal.update_selection(Point::new(Line(0), Column(1)), Side::Right);
        assert_eq!(
            terminal.selection_text(terminal.grid_selection().unwrap()),
            "L5"
        );

        processor.advance(&mut *terminal.term.lock().unwrap(), b"L8\r\n");
        let rotated = terminal
            .grid_selection()
            .expect("selection should rotate with its text");
        assert_eq!(terminal.selection_text(rotated), "L5");
        assert_eq!(
            terminal.tracked_selection_text(),
            Some((rotated, "L5".to_owned()))
        );
    }

    #[test]
    fn cleared_history_rejects_stale_selection_bounds() {
        let command = vec!["sh".to_owned(), "-c".to_owned(), "exit 0".to_owned()];
        let terminal = VtTerminal::new(10, 4, 9, 18, Path::new("."), Some(&command));
        let mut processor: Processor = Processor::new();
        let mut data = Vec::new();
        for line in 0..8 {
            data.extend_from_slice(format!("L{line}\r\n").as_bytes());
        }
        processor.advance(&mut *terminal.term.lock().unwrap(), &data);

        let stale = GridSelection {
            start: Point::new(Line(-1), Column(0)),
            end: Point::new(Line(-1), Column(1)),
            block: false,
        };
        assert_eq!(terminal.selection_text(stale), "L4");

        processor.advance(&mut *terminal.term.lock().unwrap(), b"\x1b[3J");
        assert_eq!(terminal.selection_text(stale), "");
    }

    #[test]
    fn explicit_history_clear_invalidates_tracked_selection() {
        let command = vec!["sh".to_owned(), "-c".to_owned(), "exit 0".to_owned()];
        let terminal = VtTerminal::new(10, 4, 9, 18, Path::new("."), Some(&command));
        let mut processor: Processor = Processor::new();
        let mut data = Vec::new();
        for line in 0..8 {
            data.extend_from_slice(format!("L{line}\r\n").as_bytes());
        }
        processor.advance(&mut *terminal.term.lock().unwrap(), &data);

        terminal.start_selection(
            SelectionType::Simple,
            Point::new(Line(-1), Column(0)),
            Side::Left,
        );
        terminal.update_selection(Point::new(Line(-1), Column(1)), Side::Right);
        terminal.clear_history();

        assert!(terminal.term.lock().unwrap().selection.is_none());
    }

    #[test]
    fn stale_semantic_start_after_history_clear_is_ignored() {
        let command = vec!["sh".to_owned(), "-c".to_owned(), "exit 0".to_owned()];
        let terminal = VtTerminal::new(10, 4, 9, 18, Path::new("."), Some(&command));
        let mut processor: Processor = Processor::new();
        let mut data = Vec::new();
        for line in 0..8 {
            data.extend_from_slice(format!("word{line}\r\n").as_bytes());
        }
        processor.advance(&mut *terminal.term.lock().unwrap(), &data);
        terminal.clear_history();

        terminal.start_selection(
            SelectionType::Semantic,
            Point::new(Line(-1), Column(2)),
            Side::Left,
        );

        assert!(terminal.term.lock().unwrap().selection.is_none());
        assert!(terminal.selection_drag.lock().unwrap().is_none());
    }

    #[test]
    fn stale_line_start_after_history_clear_is_ignored() {
        let command = vec!["sh".to_owned(), "-c".to_owned(), "exit 0".to_owned()];
        let terminal = VtTerminal::new(10, 4, 9, 18, Path::new("."), Some(&command));
        let mut processor: Processor = Processor::new();
        let mut data = Vec::new();
        for line in 0..8 {
            data.extend_from_slice(format!("word{line}\r\n").as_bytes());
        }
        processor.advance(&mut *terminal.term.lock().unwrap(), &data);
        terminal.clear_history();

        terminal.start_selection(
            SelectionType::Lines,
            Point::new(Line(-1), Column(2)),
            Side::Left,
        );

        assert!(terminal.term.lock().unwrap().selection.is_none());
        assert!(terminal.selection_drag.lock().unwrap().is_none());
    }

    #[test]
    fn stale_semantic_update_after_history_clear_is_ignored() {
        let command = vec!["sh".to_owned(), "-c".to_owned(), "exit 0".to_owned()];
        let terminal = VtTerminal::new(10, 4, 9, 18, Path::new("."), Some(&command));
        terminal.clear_history();
        let anchor = Point::new(Line(0), Column(2));
        terminal.start_selection(SelectionType::Semantic, anchor, Side::Left);
        let before = terminal.grid_selection();

        terminal.update_selection(Point::new(Line(-1), Column(2)), Side::Right);

        assert_eq!(terminal.grid_selection(), before);
        assert!(terminal.selection_drag.lock().unwrap().is_none());
    }

    #[test]
    fn stale_line_update_after_history_clear_is_ignored() {
        let command = vec!["sh".to_owned(), "-c".to_owned(), "exit 0".to_owned()];
        let terminal = VtTerminal::new(10, 4, 9, 18, Path::new("."), Some(&command));
        terminal.clear_history();
        let anchor = Point::new(Line(0), Column(2));
        terminal.start_selection(SelectionType::Lines, anchor, Side::Left);
        let before = terminal.grid_selection();

        terminal.update_selection(Point::new(Line(-1), Column(2)), Side::Right);

        assert_eq!(terminal.grid_selection(), before);
        assert!(terminal.selection_drag.lock().unwrap().is_none());
    }

    #[test]
    fn pixel_selection_resolves_against_the_current_grid_generation() {
        let command = vec!["sh".to_owned(), "-c".to_owned(), "exit 0".to_owned()];
        let terminal = VtTerminal::new(10, 4, 9, 18, Path::new("."), Some(&command));
        let mut processor: Processor = Processor::new();
        let mut data = Vec::new();
        for line in 0..8 {
            data.extend_from_slice(format!("word{line}\r\n").as_bytes());
        }
        processor.advance(&mut *terminal.term.lock().unwrap(), &data);
        terminal.scroll(2);
        terminal.clear_history();

        assert!(terminal.start_selection_at_pixel(SelectionType::Semantic, 19.0, 1.0, 9, 18,));
        assert_eq!(terminal.tracked_selection_text().unwrap().1, "word5");

        assert!(terminal.update_selection_at_pixel(19.0, 19.0, 9, 18));
        assert_eq!(terminal.tracked_selection_text().unwrap().1, "word5\nword6");
    }

    #[test]
    fn pixel_selection_maps_to_scrollback_cell_and_side() {
        let command = vec!["sh".to_owned(), "-c".to_owned(), "exit 0".to_owned()];
        let terminal = VtTerminal::new(10, 4, 9, 18, Path::new("."), Some(&command));
        let mut processor: Processor = Processor::new();
        let mut data = Vec::new();
        for line in 0..8 {
            data.extend_from_slice(format!("word{line}\r\n").as_bytes());
        }
        processor.advance(&mut *terminal.term.lock().unwrap(), &data);
        terminal.scroll(3);

        assert_eq!(
            pixel_selection_point(&terminal.term.lock().unwrap(), 25.0, 45.0, 10, 20),
            Some((Point::new(Line(-1), Column(2)), Side::Right))
        );
    }

    #[test]
    fn alternate_screen_switch_invalidates_selection() {
        let command = vec!["sh".to_owned(), "-c".to_owned(), "exit 0".to_owned()];
        let terminal = VtTerminal::new(10, 4, 9, 18, Path::new("."), Some(&command));
        let mut processor: Processor = Processor::new();
        processor.advance(&mut *terminal.term.lock().unwrap(), b"primary");

        terminal.start_selection(
            SelectionType::Simple,
            Point::new(Line(0), Column(0)),
            Side::Left,
        );
        terminal.update_selection(Point::new(Line(0), Column(6)), Side::Right);
        assert!(terminal.grid_selection().is_some());

        processor.advance(&mut *terminal.term.lock().unwrap(), b"\x1b[?1049h");
        assert_eq!(terminal.grid_selection(), None);
    }

    #[test]
    fn semantic_selection_keeps_expanded_anchor_while_display_scrolls() {
        let command = vec!["sh".to_owned(), "-c".to_owned(), "exit 0".to_owned()];
        let terminal = VtTerminal::new(10, 4, 9, 18, Path::new("."), Some(&command));
        let mut processor: Processor = Processor::new();
        let mut data = Vec::new();
        for line in 0..8 {
            data.extend_from_slice(format!("word{line}\r\n").as_bytes());
        }
        processor.advance(&mut *terminal.term.lock().unwrap(), &data);

        let anchor = Point::new(Line(0), Column(2));
        terminal.start_selection(SelectionType::Semantic, anchor, Side::Left);
        terminal.update_selection(anchor, Side::Right);
        assert_eq!(
            terminal.selection_text(terminal.grid_selection().unwrap()),
            "word5"
        );

        terminal.scroll(2);
        let current_top = Point::new(Line(-2), Column(2));
        terminal.update_selection(current_top, Side::Right);
        assert_eq!(
            terminal.selection_text(terminal.grid_selection().unwrap()),
            "word3\nword4\nword5"
        );
    }

    #[test]
    fn semantic_selection_tracks_expanded_anchor_through_pty_output() {
        let command = vec!["sh".to_owned(), "-c".to_owned(), "exit 0".to_owned()];
        let terminal = VtTerminal::new(10, 4, 9, 18, Path::new("."), Some(&command));
        let mut processor: Processor = Processor::new();
        let mut data = Vec::new();
        for line in 0..8 {
            data.extend_from_slice(format!("word{line}\r\n").as_bytes());
        }
        processor.advance(&mut *terminal.term.lock().unwrap(), &data);

        let anchor = Point::new(Line(0), Column(2));
        terminal.start_selection(SelectionType::Semantic, anchor, Side::Left);
        terminal.update_selection(anchor, Side::Right);
        let before = terminal.grid_selection().unwrap();
        assert_eq!(terminal.tracked_selection_text().unwrap().1, "word5");

        processor.advance(&mut *terminal.term.lock().unwrap(), b"word8\r\n");

        let after = terminal.grid_selection().unwrap();
        assert_eq!(after.start.line, before.start.line - 1);
        assert_eq!(after.end.line, before.end.line - 1);
        assert_eq!(terminal.tracked_selection_text().unwrap().1, "word5");
    }

    #[test]
    fn semantic_selection_preserves_ascii_punctuation_word_boundaries() {
        let command = vec!["sh".to_owned(), "-c".to_owned(), "exit 0".to_owned()];
        let terminal = VtTerminal::new(10, 4, 9, 18, Path::new("."), Some(&command));
        let mut processor: Processor = Processor::new();
        processor.advance(&mut *terminal.term.lock().unwrap(), b"foo-bar");

        let anchor = Point::new(Line(0), Column(1));
        terminal.start_selection(SelectionType::Semantic, anchor, Side::Left);
        terminal.update_selection(anchor, Side::Right);
        assert_eq!(
            terminal.selection_text(terminal.grid_selection().unwrap()),
            "foo"
        );
    }

    #[test]
    fn semantic_selection_on_punctuation_selects_only_that_cell() {
        let command = vec!["sh".to_owned(), "-c".to_owned(), "exit 0".to_owned()];
        let terminal = VtTerminal::new(10, 4, 9, 18, Path::new("."), Some(&command));
        let mut processor: Processor = Processor::new();
        processor.advance(&mut *terminal.term.lock().unwrap(), b"(foo)");

        let anchor = Point::new(Line(0), Column(0));
        terminal.start_selection(SelectionType::Semantic, anchor, Side::Left);
        terminal.update_selection(anchor, Side::Right);
        assert_eq!(terminal.tracked_selection_text().unwrap().1, "(");
    }

    #[test]
    fn semantic_selection_stops_at_soft_wrapped_physical_row() {
        let command = vec!["sh".to_owned(), "-c".to_owned(), "exit 0".to_owned()];
        let terminal = VtTerminal::new(5, 4, 9, 18, Path::new("."), Some(&command));
        let mut processor: Processor = Processor::new();
        processor.advance(&mut *terminal.term.lock().unwrap(), b"abcdefgh");

        let anchor = Point::new(Line(0), Column(2));
        terminal.start_selection(SelectionType::Semantic, anchor, Side::Left);
        terminal.update_selection(anchor, Side::Right);
        assert_eq!(terminal.tracked_selection_text().unwrap().1, "abcde");
    }

    #[test]
    fn line_selection_stops_at_soft_wrapped_physical_row() {
        let command = vec!["sh".to_owned(), "-c".to_owned(), "exit 0".to_owned()];
        let terminal = VtTerminal::new(5, 4, 9, 18, Path::new("."), Some(&command));
        let mut processor: Processor = Processor::new();
        processor.advance(&mut *terminal.term.lock().unwrap(), b"abcdefgh");

        let anchor = Point::new(Line(0), Column(2));
        terminal.start_selection(SelectionType::Lines, anchor, Side::Left);
        terminal.update_selection(anchor, Side::Right);
        assert_eq!(terminal.tracked_selection_text().unwrap().1, "abcde");
    }

    #[test]
    fn window_size_carries_cells_and_pixels() {
        let ws = window_size(80, 24, 9, 18);
        assert_eq!(ws.num_cols, 80);
        assert_eq!(ws.num_lines, 24);
        assert_eq!(ws.cell_width, 9);
        assert_eq!(ws.cell_height, 18);
    }

    fn segs_to_debug(segs: &[Seg]) -> Vec<(char, String)> {
        segs.iter()
            .filter_map(|s| match s {
                Seg::Pass { bytes, .. } => Some(('P', String::from_utf8_lossy(bytes).into_owned())),
                Seg::Sixel(b) => Some(('S', String::from_utf8_lossy(b).into_owned())),
                Seg::Osc { code, payload } => Some(match code {
                    OscCode::Cwd => ('7', payload.clone()),
                    OscCode::Gt => ('G', payload.clone()),
                }),
                Seg::Boundary => None,
            })
            .collect()
    }

    #[test]
    fn splitter_extracts_sixel_between_text() {
        let mut sp = SixelSplitter::default();
        let segs = sp.feed(b"hi\x1bP0;1;0q#0;2;100;0;0~~~\x1b\\bye");
        assert_eq!(
            segs_to_debug(&segs),
            vec![
                ('P', "hi".to_string()),
                ('S', "#0;2;100;0;0~~~".to_string()),
                ('P', "bye".to_string()),
            ]
        );
    }

    #[test]
    fn splitter_passes_non_sixel_dcs_through() {
        // DECRQSS ($q 中間バイトつき) は Sixel ではないのでそのまま素通し
        let mut sp = SixelSplitter::default();
        let segs = sp.feed(b"\x1bP$qm\x1b\\");
        assert_eq!(
            segs_to_debug(&segs),
            vec![('P', "\x1bP$qm\x1b\\".to_string())]
        );
    }

    #[test]
    fn splitter_handles_sixel_split_across_chunks() {
        let mut sp = SixelSplitter::default();
        let mut got = Vec::new();
        got.extend(segs_to_debug(&sp.feed(b"\x1bPq#0~~")));
        got.extend(segs_to_debug(&sp.feed(b"~-?\x1b\\done")));
        assert_eq!(
            got,
            vec![('S', "#0~~~-?".to_string()), ('P', "done".to_string())]
        );
    }

    #[test]
    fn splitter_extracts_osc7_bel() {
        let mut sp = SixelSplitter::default();
        let segs = sp.feed(b"pre\x1b]7;file://host/tmp/a%20b\x07post");
        assert_eq!(
            segs_to_debug(&segs),
            vec![
                ('P', "pre".to_string()),
                ('7', "file://host/tmp/a%20b".to_string()),
                ('P', "post".to_string()),
            ]
        );
    }

    #[test]
    fn splitter_extracts_osc7_st_across_chunks() {
        let mut sp = SixelSplitter::default();
        let mut got = Vec::new();
        got.extend(segs_to_debug(&sp.feed(b"\x1b]7;file://host/")));
        got.extend(segs_to_debug(&sp.feed(b"work\x1b\\x")));
        assert_eq!(
            got,
            vec![
                ('7', "file://host/work".to_string()),
                ('P', "x".to_string()),
            ]
        );
    }

    #[test]
    fn splitter_passes_other_osc_through() {
        let mut sp = SixelSplitter::default();
        let segs = sp.feed(b"\x1b]0;title\x1b\\ok");
        assert_eq!(
            segs_to_debug(&segs),
            vec![('P', "\x1b]0;title\x1b\\ok".to_string())]
        );
    }

    #[test]
    fn splitter_discards_oversized_osc7() {
        let mut sp = SixelSplitter::default();
        let mut input = b"\x1b]7;".to_vec();
        input.extend(std::iter::repeat(b'a').take(OSC_MAX_BYTES + 1));
        input.push(0x07);
        input.extend_from_slice(b"ok");
        let segs = sp.feed(&input);
        assert_eq!(segs_to_debug(&segs), vec![('P', "ok".to_string())]);
    }

    #[test]
    fn splitter_handles_sixel_and_osc_mix() {
        let mut sp = SixelSplitter::default();
        let segs = sp.feed(b"\x1bPqabc\x1b\\\x1b]7717;event;kind=mod\x07z");
        assert_eq!(
            segs_to_debug(&segs),
            vec![
                ('S', "abc".to_string()),
                ('G', "event;kind=mod".to_string()),
                ('P', "z".to_string()),
            ]
        );
    }

    #[test]
    fn parse_osc7_accepts_host_and_empty_host() {
        assert_eq!(
            parse_osc7("file://host/tmp/a%20b"),
            Some(("host".to_string(), PathBuf::from("/tmp/a b")))
        );
        assert_eq!(
            parse_osc7("file:///tmp"),
            Some(("".to_string(), PathBuf::from("/tmp")))
        );
    }

    #[test]
    fn parse_osc7_strips_leading_slash_of_windows_drive_path() {
        // PowerShell 等が送る Windows 形式: file://HOST/C:/Users/naoto
        assert_eq!(
            parse_osc7("file://DESKTOP/C:/Users/naoto"),
            Some(("DESKTOP".to_string(), PathBuf::from("C:/Users/naoto")))
        );
        // Unix パスの先頭スラッシュは剥がさない
        assert_eq!(
            parse_osc7("file://host/code"),
            Some(("host".to_string(), PathBuf::from("/code")))
        );
    }

    #[test]
    fn parse_osc7_accepts_percent_encoded_utf8_and_rejects_invalid() {
        assert_eq!(
            parse_osc7("file://host/%E6%97%A5%E6%9C%AC%E8%AA%9E"),
            Some(("host".to_string(), PathBuf::from("/日本語")))
        );
        assert_eq!(parse_osc7("http://host/tmp"), None);
        assert_eq!(parse_osc7("file://host/%GG"), None);
        assert_eq!(parse_osc7("file://host/%E6%97"), None);
    }

    #[test]
    fn classify_shell_location_detects_local_hosts() {
        assert_eq!(
            classify_shell_location("", PathBuf::from("/tmp"), "mybox"),
            ShellLocation::Local(PathBuf::from("/tmp"))
        );
        assert_eq!(
            classify_shell_location("localhost", PathBuf::from("/tmp"), "mybox"),
            ShellLocation::Local(PathBuf::from("/tmp"))
        );
        assert_eq!(
            classify_shell_location("MYBOX", PathBuf::from("/tmp"), "mybox"),
            ShellLocation::Local(PathBuf::from("/tmp"))
        );
        assert_eq!(
            classify_shell_location("other", PathBuf::from("/home/n"), "mybox"),
            ShellLocation::Remote {
                host: "other".to_string(),
                path: PathBuf::from("/home/n"),
            }
        );
    }

    #[test]
    fn responds_to_text_area_pixel_size_query() {
        use crate::vt::scroll::Processor;
        use alacritty_terminal::term::{Config, Term};

        let (writer, buf) = dummy_writer();
        let winsize = Arc::new(Mutex::new(window_size(80, 24, 9, 18)));
        let proxy = EventProxy {
            writer,
            winsize,
            bell: Default::default(),
            title: Default::default(),
        };

        let size = GridSize {
            cols: 80,
            lines: 24,
        };
        let mut term = Term::new(Config::default(), &size, proxy);
        let mut processor: Processor = Processor::new();

        // CSI 14 t = テキスト領域をピクセルで報告させる → 応答 CSI 4 ; H ; W t
        processor.advance(&mut term, b"\x1b[14t");
        let out = String::from_utf8(buf.lock().unwrap().clone()).unwrap();
        // 幅=80*9=720, 高さ=24*18=432
        assert_eq!(out, "\x1b[4;432;720t", "CSI 14t の応答が想定と違う");
    }

    #[test]
    fn place_sixel_stores_image_and_advances_cursor() {
        use crate::vt::scroll::Processor;
        use alacritty_terminal::term::{Config, Term};

        let (writer, _buf) = dummy_writer();
        let winsize = Arc::new(Mutex::new(window_size(80, 24, 10, 20)));
        let proxy = EventProxy {
            writer,
            winsize: winsize.clone(),
            bell: Default::default(),
            title: Default::default(),
        };
        let term = Arc::new(Mutex::new(Term::new(
            Config::default(),
            &GridSize {
                cols: 80,
                lines: 24,
            },
            proxy,
        )));
        let images: Arc<Mutex<Vec<PositionedImage>>> = Arc::new(Mutex::new(Vec::new()));
        let mut processor = Processor::new();

        // chafa 風のペイロード（ラスタ属性 20x12, 赤を3画素）
        let payload = b"\"1;1;20;12#0;2;100;0;0#0~~~";
        place_sixel(payload, &term, &images, &winsize, &mut processor);

        let imgs = images.lock().unwrap();
        assert_eq!(imgs.len(), 1, "画像が1枚登録される");
        assert_eq!(imgs[0].width, 20);
        assert!(imgs[0].height >= 12);
        // RGB(3byte) × width × height
        assert_eq!(
            imgs[0].data.len(),
            (imgs[0].width * imgs[0].height * 3) as usize
        );
        // カーソルは画像の高さ分(12px/20px=1行)だけ下がっている
        let row = term.lock().unwrap().grid().cursor.point.line.0;
        assert!(row >= 1, "カーソルが画像の下へ送られている (row={row})");
    }

    #[test]
    fn scrollback_shows_history_after_scroll() {
        use crate::vt::scroll::Processor;
        use alacritty_terminal::grid::Scroll;
        use alacritty_terminal::term::{Config, Term};

        let (writer, _buf) = dummy_writer();
        let winsize = Arc::new(Mutex::new(window_size(20, 5, 10, 20)));
        let proxy = EventProxy {
            writer,
            winsize,
            bell: Default::default(),
            title: Default::default(),
        };
        let mut term = Term::new(Config::default(), &GridSize { cols: 20, lines: 5 }, proxy);
        let mut processor: Processor = Processor::new();

        // 画面(5行)より多い 20 行を出力 → 履歴に積まれる
        let mut data = Vec::new();
        for n in 0..20 {
            data.extend_from_slice(format!("L{n}\r\n").as_bytes());
        }
        processor.advance(&mut term, &data);

        // snapshot と同じく「表示行 = グリッド行 + display_offset」で画面トップ(行0)を読む。
        // スクロールした履歴は display_iter 上では負の行番号で来るため、offset を足す。
        let top_line = |term: &Term<EventProxy>| -> String {
            let offset = term.grid().display_offset() as i32;
            let content = term.renderable_content();
            let mut s = String::new();
            for ind in content.display_iter {
                if ind.point.line.0 + offset == 0 {
                    s.push(ind.c);
                }
            }
            s.trim_end().to_string()
        };

        // Delta(正) = 過去(上)方向。3行さかのぼると画面トップが変わる。
        let before = top_line(&term);
        term.scroll_display(Scroll::Delta(3));
        let after = top_line(&term);
        assert_ne!(before, after, "スクロールで画面トップ行が変わるはず");

        // 最上部まで遡ると先頭行 L0 が画面トップに来る。
        term.scroll_display(Scroll::Delta(1000));
        assert_eq!(top_line(&term), "L0", "最上部で先頭行 L0 が画面トップ");
    }

    #[test]
    fn color_index_cube_and_grayscale_are_config_independent() {
        // 6x6x6 キューブ: 16=黒, 231=白
        assert_eq!(color_index_to_rgb(16), Rgb { r: 0, g: 0, b: 0 });
        assert_eq!(
            color_index_to_rgb(231),
            Rgb {
                r: 255,
                g: 255,
                b: 255
            }
        );
        // 196 = 赤(5,0,0) -> (255,0,0)
        assert_eq!(color_index_to_rgb(196), Rgb { r: 255, g: 0, b: 0 });
        // グレースケール: 232=8, 255=238（v=8+10*23）
        assert_eq!(color_index_to_rgb(232), Rgb { r: 8, g: 8, b: 8 });
        assert_eq!(
            color_index_to_rgb(255),
            Rgb {
                r: 238,
                g: 238,
                b: 238
            }
        );
    }
    #[cfg(unix)]
    #[test]
    #[ignore = "requires the less executable; run explicitly for live PTY verification"]
    fn live_less_copy_crosses_blank_lines() {
        use crate::tui_copy::TuiCopy;
        use std::time::Duration;
        let dir = std::env::temp_dir().join(format!("gototerm-less-blank-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("test.txt");
        let source: Vec<String> = (1..=40)
            .flat_map(|n| {
                let mut rows = vec![format!("ROW{n:03}")];
                if n % 4 == 0 {
                    rows.push(String::new());
                }
                rows
            })
            .collect();
        std::fs::write(&file, source.join("\n") + "\n").unwrap();
        let command = vec![
            "less".into(),
            "-+F".into(),
            "-+X".into(),
            file.to_string_lossy().into_owned(),
        ];
        let terminal = VtTerminal::new(40, 10, 9, 18, &dir, Some(&command));
        std::thread::sleep(Duration::from_millis(500));
        let mut copy = TuiCopy::new(terminal.copy_frame(), 0, 0, 1000);
        copy.select(SelectionType::Lines);
        copy.move_cursor(8, 0);
        for _ in 0..20 {
            terminal.write(crate::input::cursor_key_sequence(
                crate::input::CursorKey::Down,
                terminal.application_cursor_mode(),
            ));
            std::thread::sleep(Duration::from_millis(200));
            let mut frame = terminal.copy_frame();
            if copy.awaiting_paint(&frame) {
                terminal.settle_pending();
                frame = terminal.copy_frame();
            }
            assert!(copy.observe_scroll(frame, true), "{:?}", copy.stopped);
        }
        assert_eq!(copy.text().unwrap(), source[..29].join("\n"));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
