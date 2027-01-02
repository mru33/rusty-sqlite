//! Output modes for the CLI: mode selection, `.mode` options and rendering.
//!
//! The reference shell delegates result formatting to its QRF helper. This
//! module mirrors the relevant parts of that specification so each mode and
//! option produces the same bytes as the reference shell.

use std::{fmt::Write as _, io::Write as _};

use rusty_sqlite::{exec::executor, storage::record::Value};

use crate::{boolean_value, shell_integer, write_stdout};

const DFLT_CHAR_LIMIT: i32 = 300;
const DFLT_LINE_LIMIT: i32 = 5;
const DFLT_TITLE_LIMIT: i32 = 20;
const DFLT_MULTI_INSERT: u32 = 3000;
const MAX_WIDTH: i32 = 10_000;
const DEFAULT_SCREEN_WIDTH: i32 = 80;

/// Whether column headers are shown.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Titles {
    No,
    Yes,
    Always,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Align {
    Auto,
    Left,
    Center,
    Right,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Border {
    Auto,
    Off,
    On,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum WordWrap {
    Auto,
    Off,
    On,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Escape {
    Auto,
    Off,
    Ascii,
    Symbol,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TextEncoding {
    Plain,
    Sql,
    Csv,
    Html,
    Tcl,
    Json,
    Relaxed,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BlobEncoding {
    Auto,
    Text,
    Sql,
    Hex,
    Tcl,
    Json,
    Size,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Style {
    List,
    Box,
    Column,
    Count,
    Html,
    Insert,
    Json,
    JObject,
    Line,
    Markdown,
    Off,
    Table,
}

/// All output formats supported by `.mode`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    Ascii,
    Box,
    C,
    Column,
    Count,
    Csv,
    Html,
    Insert,
    JAtom,
    JObject,
    Json,
    Line,
    List,
    Markdown,
    Off,
    Psql,
    QBox,
    Quote,
    Split,
    Table,
    Tabs,
    Tcl,
    Www,
}

#[derive(Clone, Copy)]
struct ModeInfo {
    name: &'static str,
    col_sep: Option<&'static str>,
    row_sep: Option<&'static str>,
    null: Option<&'static str>,
    text: TextEncoding,
    title: TextEncoding,
    blob: BlobEncoding,
    /// `None` means headers are not applicable (count/off).
    titles: Option<Titles>,
    style: Style,
    /// 0: other, 1: line, 2: columnar.
    cx: u8,
    border_off: bool,
    split_column: bool,
    row_count: bool,
}

const MODE_INFO: [ModeInfo; 23] = [
    ModeInfo {
        name: "ascii",
        col_sep: Some("\u{1f}"),
        row_sep: Some("\u{1e}"),
        null: Some(""),
        text: TextEncoding::Plain,
        title: TextEncoding::Plain,
        blob: BlobEncoding::Auto,
        titles: Some(Titles::No),
        style: Style::List,
        cx: 0,
        border_off: false,
        split_column: false,
        row_count: false,
    },
    ModeInfo {
        name: "box",
        col_sep: None,
        row_sep: None,
        null: Some(""),
        text: TextEncoding::Plain,
        title: TextEncoding::Plain,
        blob: BlobEncoding::Auto,
        titles: Some(Titles::Always),
        style: Style::Box,
        cx: 2,
        border_off: false,
        split_column: false,
        row_count: false,
    },
    ModeInfo {
        name: "c",
        col_sep: Some(","),
        row_sep: Some("\n"),
        null: Some("NULL"),
        text: TextEncoding::Tcl,
        title: TextEncoding::Tcl,
        blob: BlobEncoding::Tcl,
        titles: Some(Titles::No),
        style: Style::List,
        cx: 0,
        border_off: false,
        split_column: false,
        row_count: false,
    },
    ModeInfo {
        name: "column",
        col_sep: None,
        row_sep: None,
        null: Some(""),
        text: TextEncoding::Plain,
        title: TextEncoding::Plain,
        blob: BlobEncoding::Auto,
        titles: Some(Titles::Always),
        style: Style::Column,
        cx: 2,
        border_off: false,
        split_column: false,
        row_count: false,
    },
    ModeInfo {
        name: "count",
        col_sep: None,
        row_sep: None,
        null: None,
        text: TextEncoding::Plain,
        title: TextEncoding::Plain,
        blob: BlobEncoding::Auto,
        titles: None,
        style: Style::Count,
        cx: 0,
        border_off: false,
        split_column: false,
        row_count: false,
    },
    ModeInfo {
        name: "csv",
        col_sep: Some(","),
        row_sep: Some("\r\n"),
        null: Some(""),
        text: TextEncoding::Csv,
        title: TextEncoding::Csv,
        blob: BlobEncoding::Auto,
        titles: Some(Titles::No),
        style: Style::List,
        cx: 0,
        border_off: false,
        split_column: false,
        row_count: false,
    },
    ModeInfo {
        name: "html",
        col_sep: None,
        row_sep: None,
        null: Some("null"),
        text: TextEncoding::Html,
        title: TextEncoding::Html,
        blob: BlobEncoding::Auto,
        titles: Some(Titles::Always),
        style: Style::Html,
        cx: 0,
        border_off: false,
        split_column: false,
        row_count: false,
    },
    ModeInfo {
        name: "insert",
        col_sep: None,
        row_sep: None,
        null: Some("NULL"),
        text: TextEncoding::Sql,
        title: TextEncoding::Sql,
        blob: BlobEncoding::Auto,
        titles: Some(Titles::No),
        style: Style::Insert,
        cx: 0,
        border_off: false,
        split_column: false,
        row_count: false,
    },
    ModeInfo {
        name: "jatom",
        col_sep: Some(","),
        row_sep: Some("\n"),
        null: Some("null"),
        text: TextEncoding::Json,
        title: TextEncoding::Json,
        blob: BlobEncoding::Auto,
        titles: Some(Titles::No),
        style: Style::List,
        cx: 0,
        border_off: false,
        split_column: false,
        row_count: false,
    },
    ModeInfo {
        name: "jobject",
        col_sep: None,
        row_sep: Some("\n"),
        null: Some("null"),
        text: TextEncoding::Json,
        title: TextEncoding::Json,
        blob: BlobEncoding::Auto,
        titles: None,
        style: Style::JObject,
        cx: 0,
        border_off: false,
        split_column: false,
        row_count: false,
    },
    ModeInfo {
        name: "json",
        col_sep: None,
        row_sep: None,
        null: Some("null"),
        text: TextEncoding::Json,
        title: TextEncoding::Json,
        blob: BlobEncoding::Auto,
        titles: None,
        style: Style::Json,
        cx: 0,
        border_off: false,
        split_column: false,
        row_count: false,
    },
    ModeInfo {
        name: "line",
        col_sep: Some(": "),
        row_sep: Some("\n"),
        null: Some(""),
        text: TextEncoding::Plain,
        title: TextEncoding::Plain,
        blob: BlobEncoding::Auto,
        titles: None,
        style: Style::Line,
        cx: 1,
        border_off: false,
        split_column: false,
        row_count: false,
    },
    ModeInfo {
        name: "list",
        col_sep: Some("|"),
        row_sep: Some("\n"),
        null: Some(""),
        text: TextEncoding::Plain,
        title: TextEncoding::Plain,
        blob: BlobEncoding::Auto,
        titles: Some(Titles::No),
        style: Style::List,
        cx: 0,
        border_off: false,
        split_column: false,
        row_count: false,
    },
    ModeInfo {
        name: "markdown",
        col_sep: None,
        row_sep: None,
        null: Some(""),
        text: TextEncoding::Plain,
        title: TextEncoding::Plain,
        blob: BlobEncoding::Auto,
        titles: Some(Titles::Always),
        style: Style::Markdown,
        cx: 2,
        border_off: false,
        split_column: false,
        row_count: false,
    },
    ModeInfo {
        name: "off",
        col_sep: None,
        row_sep: None,
        null: None,
        text: TextEncoding::Plain,
        title: TextEncoding::Plain,
        blob: BlobEncoding::Auto,
        titles: None,
        style: Style::Off,
        cx: 0,
        border_off: false,
        split_column: false,
        row_count: false,
    },
    ModeInfo {
        name: "psql",
        col_sep: None,
        row_sep: None,
        null: Some(""),
        text: TextEncoding::Plain,
        title: TextEncoding::Plain,
        blob: BlobEncoding::Auto,
        titles: Some(Titles::Always),
        style: Style::Table,
        cx: 2,
        border_off: true,
        split_column: false,
        row_count: true,
    },
    ModeInfo {
        name: "qbox",
        col_sep: None,
        row_sep: None,
        null: Some("NULL"),
        text: TextEncoding::Sql,
        title: TextEncoding::Plain,
        blob: BlobEncoding::Auto,
        titles: Some(Titles::Always),
        style: Style::Box,
        cx: 2,
        border_off: false,
        split_column: false,
        row_count: false,
    },
    ModeInfo {
        name: "quote",
        col_sep: Some(","),
        row_sep: Some("\n"),
        null: Some("NULL"),
        text: TextEncoding::Sql,
        title: TextEncoding::Sql,
        blob: BlobEncoding::Auto,
        titles: Some(Titles::No),
        style: Style::List,
        cx: 0,
        border_off: false,
        split_column: false,
        row_count: false,
    },
    ModeInfo {
        name: "split",
        col_sep: None,
        row_sep: None,
        null: Some(""),
        text: TextEncoding::Plain,
        title: TextEncoding::Plain,
        blob: BlobEncoding::Auto,
        titles: Some(Titles::No),
        style: Style::Column,
        cx: 2,
        border_off: false,
        split_column: true,
        row_count: false,
    },
    ModeInfo {
        name: "table",
        col_sep: None,
        row_sep: None,
        null: Some(""),
        text: TextEncoding::Plain,
        title: TextEncoding::Plain,
        blob: BlobEncoding::Auto,
        titles: Some(Titles::Always),
        style: Style::Table,
        cx: 2,
        border_off: false,
        split_column: false,
        row_count: false,
    },
    ModeInfo {
        name: "tabs",
        col_sep: Some("\t"),
        row_sep: Some("\n"),
        null: Some(""),
        text: TextEncoding::Csv,
        title: TextEncoding::Csv,
        blob: BlobEncoding::Auto,
        titles: Some(Titles::No),
        style: Style::List,
        cx: 0,
        border_off: false,
        split_column: false,
        row_count: false,
    },
    ModeInfo {
        name: "tcl",
        col_sep: Some(" "),
        row_sep: Some("\n"),
        null: Some("\"\""),
        text: TextEncoding::Tcl,
        title: TextEncoding::Tcl,
        blob: BlobEncoding::Tcl,
        titles: Some(Titles::No),
        style: Style::List,
        cx: 0,
        border_off: false,
        split_column: false,
        row_count: false,
    },
    ModeInfo {
        name: "www",
        col_sep: None,
        row_sep: None,
        null: Some("null"),
        text: TextEncoding::Html,
        title: TextEncoding::Html,
        blob: BlobEncoding::Auto,
        titles: Some(Titles::Always),
        style: Style::Html,
        cx: 0,
        border_off: false,
        split_column: false,
        row_count: false,
    },
];

impl Mode {
    fn index(self) -> usize {
        self as usize
    }

    fn info(self) -> &'static ModeInfo {
        &MODE_INFO[self.index()]
    }

    fn parse_builtin(name: &str) -> Option<Self> {
        const MODES: [Mode; 23] = [
            Mode::Ascii,
            Mode::Box,
            Mode::C,
            Mode::Column,
            Mode::Count,
            Mode::Csv,
            Mode::Html,
            Mode::Insert,
            Mode::JAtom,
            Mode::JObject,
            Mode::Json,
            Mode::Line,
            Mode::List,
            Mode::Markdown,
            Mode::Off,
            Mode::Psql,
            Mode::QBox,
            Mode::Quote,
            Mode::Split,
            Mode::Table,
            Mode::Tabs,
            Mode::Tcl,
            Mode::Www,
        ];
        MODES.iter().copied().find(|mode| mode.info().name == name)
    }

    pub fn name(self) -> &'static str {
        self.info().name
    }
}

/// Current output mode and all of its options.
#[allow(clippy::struct_excessive_bools)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModeState {
    pub mode: Mode,
    pub text: TextEncoding,
    pub title_encoding: TextEncoding,
    pub blob: BlobEncoding,
    pub titles: Titles,
    /// True after `.headers` (the shell's `MFLG_HDR`).
    pub header_override: bool,
    pub word_wrap: WordWrap,
    pub wrap: i32,
    pub border: Border,
    pub align: Vec<Align>,
    pub widths: Vec<i32>,
    pub nullvalue: String,
    pub col_separator: String,
    pub row_separator: String,
    /// True when the separator is the shell's unset/NULL value (tty mode).
    pub col_separator_null: bool,
    pub row_separator_null: bool,
    pub table_name: String,
    pub char_limit: i32,
    pub line_limit: i32,
    pub title_limit: i32,
    pub multi_insert: u32,
    pub row_count: bool,
    pub screen_width: i32,
    pub auto_screen_width: bool,
    pub split_column: bool,
    pub escape: Escape,
    pub ifmt: Option<String>,
    pub fpfmt: Option<String>,
    pub text_jsonb: Option<bool>,
}

impl Default for ModeState {
    fn default() -> Self {
        Self {
            mode: Mode::List,
            text: TextEncoding::Plain,
            title_encoding: TextEncoding::Plain,
            blob: BlobEncoding::Auto,
            titles: Titles::No,
            header_override: false,
            word_wrap: WordWrap::Auto,
            wrap: 0,
            border: Border::Auto,
            align: Vec::new(),
            widths: Vec::new(),
            nullvalue: String::new(),
            col_separator: "|".to_owned(),
            row_separator: "\n".to_owned(),
            col_separator_null: false,
            row_separator_null: false,
            table_name: String::new(),
            char_limit: 0,
            line_limit: 0,
            title_limit: 0,
            multi_insert: 0,
            row_count: false,
            screen_width: 0,
            auto_screen_width: false,
            split_column: false,
            escape: Escape::Auto,
            ifmt: None,
            fpfmt: None,
            text_jsonb: None,
        }
    }
}

impl ModeState {
    fn info(&self) -> &'static ModeInfo {
        self.mode.info()
    }

    /// Applies a built-in mode's defaults, like the shell's `modeChange()`.
    pub fn apply_mode(&mut self, mode: Mode) {
        let info = mode.info();
        self.mode = mode;
        if let Some(separator) = info.col_sep {
            separator.clone_into(&mut self.col_separator);
            self.col_separator_null = false;
        }
        if let Some(separator) = info.row_sep {
            separator.clone_into(&mut self.row_separator);
            self.row_separator_null = false;
        }
        if let Some(null) = info.null {
            null.clone_into(&mut self.nullvalue);
        }
        self.text = info.text;
        self.blob = info.blob;
        if !self.header_override {
            self.titles = info.titles.unwrap_or(Titles::No);
        }
        self.title_encoding = info.title;
        self.border = if info.border_off {
            Border::Off
        } else {
            Border::Auto
        };
        self.split_column = info.split_column;
        if info.split_column {
            self.auto_screen_width = true;
        }
        self.row_count = info.row_count;
    }

    fn apply_mode_name(&mut self, name: &str, tags: &[(String, ModeState)]) -> bool {
        if name == "batch" {
            let header_override = self.header_override;
            *self = Self::default();
            self.header_override = header_override;
            self.apply_mode(Mode::List);
            self.char_limit = 0;
            self.line_limit = 0;
            self.title_limit = 0;
            true
        } else if name == "tty" {
            let header_override = self.header_override;
            *self = Self::default();
            self.header_override = header_override;
            self.col_separator.clear();
            self.row_separator.clear();
            self.col_separator_null = true;
            self.row_separator_null = true;
            self.apply_mode(Mode::QBox);
            self.auto_screen_width = true;
            self.text = TextEncoding::Relaxed;
            self.char_limit = DFLT_CHAR_LIMIT;
            self.line_limit = DFLT_LINE_LIMIT;
            self.title_limit = DFLT_TITLE_LIMIT;
            self.text_jsonb = Some(true);
            self.multi_insert = DFLT_MULTI_INSERT;
            true
        } else if let Some(mode) = Mode::parse_builtin(name) {
            self.apply_mode(mode);
            true
        } else if let Some((_, saved)) = tags.iter().find(|(tag, _)| tag == name) {
            *self = saved.clone();
            true
        } else {
            false
        }
    }

    fn effective_col_separator(&self) -> &str {
        if self.col_separator_null {
            ","
        } else {
            &self.col_separator
        }
    }

    fn effective_row_separator(&self) -> &str {
        if self.row_separator_null {
            "\n"
        } else {
            &self.row_separator
        }
    }

    fn effective_escape(&self) -> Escape {
        match self.escape {
            Escape::Auto => {
                if self.effective_text() == TextEncoding::Csv {
                    Escape::Off
                } else {
                    Escape::Ascii
                }
            }
            other => other,
        }
    }

    fn effective_text(&self) -> TextEncoding {
        match self.info().style {
            Style::Json | Style::JObject => TextEncoding::Json,
            Style::Html => TextEncoding::Html,
            Style::Insert => TextEncoding::Sql,
            _ => self.text,
        }
    }

    fn effective_title(&self, style: Style) -> TextEncoding {
        if style == Style::Html {
            TextEncoding::Html
        } else {
            self.title_encoding
        }
    }

    fn word_wrap_enabled(&self) -> bool {
        self.word_wrap != WordWrap::Off
    }

    fn screen_width(&self) -> i32 {
        if self.auto_screen_width {
            DEFAULT_SCREEN_WIDTH
        } else {
            self.screen_width
        }
    }

    /// Chooses 3, 4, 5 or 0 for the titles part of `.mode`'s description,
    /// mirroring the shell's `modeTitleDsply()` truth table.
    fn title_display(&self, all: bool) -> i32 {
        let info = self.info();
        let Some(default_titles) = info.titles else {
            return 0;
        };
        let mut b_t = match self.titles {
            Titles::No => 1,
            Titles::Yes => 2,
            Titles::Always => 3,
        };
        let mut e_t = match self.title_encoding {
            TextEncoding::Plain => 1,
            TextEncoding::Sql => 2,
            TextEncoding::Csv => 3,
            TextEncoding::Html => 4,
            TextEncoding::Tcl => 5,
            TextEncoding::Json => 6,
            TextEncoding::Relaxed => 7,
        };
        let b_h = match default_titles {
            Titles::No => 1,
            Titles::Yes => 2,
            Titles::Always => 3,
        };
        let e_h = match info.title {
            TextEncoding::Plain => 1,
            TextEncoding::Sql => 2,
            TextEncoding::Csv => 3,
            TextEncoding::Html => 4,
            TextEncoding::Tcl => 5,
            TextEncoding::Json => 6,
            TextEncoding::Relaxed => 7,
        };
        let mut v: u64 = 0x0133_0133_1122_0102;
        if e_t == 0 {
            e_t = e_h;
        }
        if b_t == 0 {
            b_t = b_h;
        }
        if e_t != e_h {
            v >>= 32;
        }
        if b_t != b_h {
            v >>= 16;
        }
        if b_t < 2 {
            v >>= 8;
        }
        if !all {
            v >>= 4;
        }
        v &= 3;
        if self.titles == Titles::Always {
            if v == 3 {
                v = 5;
            }
            if v == 2 {
                v = 3;
            }
        } else if v == 3 {
            v = 4;
        }
        v as i32
    }

    /// The text `.mode` prints for the current settings.
    #[allow(clippy::too_many_lines)]
    pub fn describe(&self, verbose: bool, once_active: bool) -> String {
        let info = self.info();
        let mut out = String::new();
        if once_active {
            out.push_str("--once ");
        }
        out.push_str(info.name);

        if verbose || (!self.align.is_empty() && info.cx == 2) {
            out.push_str(" --align \"");
            for align in &self.align {
                out.push(match align {
                    Align::Auto | Align::Left => 'L',
                    Align::Center => 'C',
                    Align::Right => 'R',
                });
            }
            out.push('"');
        }
        if verbose || (self.border == Border::Off) != info.border_off {
            out.push_str(if self.border == Border::Off {
                " --border off"
            } else {
                " --border on"
            });
        }
        if verbose || self.blob != BlobEncoding::Auto {
            out.push_str(" --blob-quote ");
            out.push_str(match self.blob {
                BlobEncoding::Auto => "auto",
                BlobEncoding::Text => "text",
                BlobEncoding::Sql => "sql",
                BlobEncoding::Hex => "hex",
                BlobEncoding::Tcl => "tcl",
                BlobEncoding::Json => "json",
                BlobEncoding::Size => "size",
            });
        }
        if verbose
            || info
                .col_sep
                .is_some_and(|separator| separator != self.col_separator)
        {
            out.push_str(" --colsep ");
            out.push_str(&output_c_string(&self.col_separator));
        }
        if verbose || self.escape != Escape::Auto {
            out.push_str(" --escape ");
            out.push_str(match self.escape {
                Escape::Auto => "auto",
                Escape::Off => "off",
                Escape::Ascii => "ascii",
                Escape::Symbol => "symbol",
            });
        }
        if verbose || self.fpfmt.is_some() {
            out.push_str(" --fpfmt ");
            out.push_str(self.fpfmt.as_deref().unwrap_or("auto"));
        }
        if verbose || self.ifmt.is_some() {
            out.push_str(" --ifmt ");
            out.push_str(self.ifmt.as_deref().unwrap_or("auto"));
        }
        if verbose
            || (self.line_limit > 0 && info.cx > 0)
            || self.char_limit > 0
            || (self.title_limit > 0 && info.cx > 0)
        {
            if self.line_limit == 0 && self.char_limit == 0 && self.title_limit == 0 {
                out.push_str(" --limits off");
            } else if self.line_limit == DFLT_LINE_LIMIT
                && self.char_limit == DFLT_CHAR_LIMIT
                && self.title_limit == DFLT_TITLE_LIMIT
            {
                out.push_str(" --limits on");
            } else {
                let _ = write!(
                    out,
                    " --limits {},{},{}",
                    self.line_limit, self.char_limit, self.title_limit
                );
            }
        }
        if verbose {
            let _ = write!(out, " --multiinsert {}", self.multi_insert);
        }
        if verbose || info.null.is_some_and(|null| null != self.nullvalue) {
            out.push_str(" --null ");
            out.push_str(&output_c_string(&self.nullvalue));
        }
        if verbose
            || (info.text != self.text
                && (info.text != TextEncoding::Plain || self.text != TextEncoding::Plain))
        {
            out.push_str(" --quote ");
            out.push_str(match self.text {
                TextEncoding::Plain => "off",
                TextEncoding::Sql => "sql",
                TextEncoding::Csv => "csv",
                TextEncoding::Html => "html",
                TextEncoding::Tcl => "tcl",
                TextEncoding::Json => "json",
                TextEncoding::Relaxed => "relaxed",
            });
        }
        if verbose || self.row_count != info.row_count {
            out.push_str(if self.row_count {
                " --rowcount on"
            } else {
                " --rowcount off"
            });
        }
        if verbose
            || info
                .row_sep
                .is_some_and(|separator| separator != self.row_separator)
        {
            out.push_str(" --rowsep ");
            out.push_str(&output_c_string(&self.row_separator));
        }
        if verbose || (info.cx != 0 && (self.screen_width > 0 || self.auto_screen_width)) {
            if self.auto_screen_width {
                out.push_str(" --sw auto");
            } else {
                let _ = write!(out, " --sw {}", self.screen_width);
            }
        }
        if verbose || self.mode == Mode::Insert {
            out.push_str(" --tablename ");
            out.push_str(&output_c_string(&self.table_name));
        }
        if verbose || self.text_jsonb.is_some() {
            out.push_str(if self.text_jsonb == Some(true) {
                " --textjsonb on"
            } else {
                " --textjsonb off"
            });
        }
        let title = self.title_display(verbose);
        match title {
            1 => out.push_str(" --titles off"),
            2 => out.push_str(" --titles on"),
            3 => out.push_str(" --titles always"),
            4..=5 => {
                let encoding = match self.title_encoding {
                    TextEncoding::Sql => "sql",
                    TextEncoding::Csv => "csv",
                    TextEncoding::Html => "html",
                    TextEncoding::Tcl => "tcl",
                    TextEncoding::Json => "json",
                    TextEncoding::Relaxed | TextEncoding::Plain => "plain",
                };
                let _ = write!(out, " --titles {encoding}");
                if title == 5 {
                    out.push_str(" --titles always");
                }
            }
            _ => {}
        }
        if !self.widths.is_empty() && (verbose || info.cx == 2) {
            out.push_str(" --widths ");
            for (index, width) in self.widths.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                let _ = write!(out, "{width}");
            }
        } else if verbose {
            out.push_str(" --widths \"\"");
        }
        if verbose || (info.cx > 0 && self.word_wrap != WordWrap::Auto) {
            if verbose {
                out.push_str(if self.word_wrap == WordWrap::On {
                    " --wordwrap on"
                } else {
                    " --wordwrap off"
                });
            }
            if self.wrap != 0 {
                let _ = write!(out, " --wrap {}", self.wrap);
            }
            if !verbose {
                out.push_str(" --ww");
            }
        }
        out
    }

    pub fn set_headers(&mut self, titles: Titles) {
        self.titles = titles;
        self.header_override = true;
        self.title_encoding = self.info().title;
    }
}

/// Quotes a string the way `.show` and `.mode` do (C string escapes).
pub fn output_c_string(text: &str) -> String {
    let mut out = String::from("\"");
    for c in text.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\u{0c}' => out.push_str("\\f"),
            c if c.is_ascii() && !(0x20..0x7f).contains(&u32::from(c)) => {
                let _ = write!(out, "\\{:03o}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Prints the detailed help text shown by `.help mode` / `.help .mode`.
pub fn print_help() {
    write_stdout(MODE_HELP.as_bytes());
}

const MODE_HELP: &str = r#"USAGE: .mode [MODE] [OPTIONS]

Change the output mode to MODE and/or apply OPTIONS to the output mode.
Arguments are processed from left to right.  If no arguments, show the
current output mode and relevant options.  Use the --list option to get
a list of available MODE values.  Use -v to show all the current output
mode settings.

Options:
  --align STRING           Set the alignment of text in columnar modes
                           String consists of characters 'L', 'C', 'R'
                           meaning "left", "centered", and "right", with
                           one letter per column starting from the left.
                           Unspecified alignment defaults to 'L'.
  --blob-quote ARG         ARG can be "auto", "text", "sql", "hex", "tcl",
                           "json", or "size".  Default is "auto".
  --border on|off          Show outer border on "box" and "table" modes.
  --charlimit N            Set the maximum number of output characters to
                           show for any single SQL value to N. Longer values
                           truncated. Zero means "no limit".
  --colsep STRING          Use STRING as the column separator
  --escape ESC             Enable/disable escaping of control characters
                           found in the output. ESC can be "auto", "off",
                           "ascii", or "symbol".  Default is "auto"
  --fpfmt STRING           String is a printf-style format string used to
                           render floating-point values.
  --ifmt STRING            String is a printf-style format string used to
                           render integer values.
  --linelimit N            Set the maximum number of output lines to show for
                           any single SQL value to N. Longer values are
                           truncated. Zero means "no limit". Only works
                           in "line" mode and in columnar modes.
  --limits L,C,T           Shorthand for "--linelimit L --charlimit C
                           --titlelimit T". The ",T" can be omitted in which
                           case the --titlelimit is unchanged.  The argument
                           can also be "off" to mean "0,0,0" or "on" to
                           mean "5,300,20".
  --list                   List available modes
  --multiinsert N          In "insert" mode, put multiple rows on a single
                           INSERT statement until the size exceeds N bytes.
  --null STRING            Render SQL NULL values as the given string
  --once                   Setting changes to the right are reverted after
                           the next SQL command.
  --quote ARG              Enable/disable quoting of text. ARG can be
                           "off", "on", "sql", "relaxed", "csv", "html",
                           "tcl", or "json". "off" means show the text as-is.
                           "on" is an alias for "sql".
  --reset                  Changes all mode settings back to their default.
  --rowcount BOOLEAN       Show "(N rows)" at the end of query results.
  --rowsep STRING          Use STRING as the row separator
  --sw|--screenwidth N     Declare the screen width of the output device
                           to be N characters.  An attempt may be made to
                           wrap output text to fit within this limit. Zero
                           means "no limit".  Or N can be "auto" to set the
                           width automatically.
  --tablename NAME         Set the name of the table for "insert" mode.
  --tag NAME               Save current settings as a new mode called NAME.
  --textjsonb BOOLEAN      If enabled, JSONB text is displayed as text JSON.
  --title ARG              Whether or not to show column headers, and if so
                           how to encode them.  ARG can be "off", "on",
                           "always", "sql", "csv", "html", "tcl", or "json".
  --titlelimit N           Limit the length of column titles to N characters.
  -v|--verbose             Verbose output
  --widths LIST            Set the columns widths for columnar modes. The
                           argument is a list of integers, one for each
                           column. A "0" width means use a dynamic width
                           based on the actual width of data. If there are
                           fewer entries in LIST than columns, "0" is used
                           for the unspecified widths.
  --wordwrap BOOLEAN       Enable/disable word wrapping
  --wrap N                 Wrap columns wider than N characters
  --ww                     Shorthand for "--wordwrap on"
"#;

/// The `.mode` command. Returns true when it succeeded.
#[allow(clippy::too_many_lines)]
pub fn mode_command(
    state: &mut ModeState,
    tags: &mut Vec<(String, ModeState)>,
    once_saved: &mut Option<ModeState>,
    args: &[String],
    line: &str,
    location: &str,
) -> bool {
    let mut changed = false;
    let mut verbose = false;
    let mut mode_index = 0usize;
    let mut index = 1usize;

    while index < args.len() {
        let raw = &args[index];
        let option = raw.trim_start_matches('-');
        let is_option = raw.starts_with('-');

        if !is_option && mode_index == 0 {
            if state.apply_mode_name(raw, tags) {
                mode_index = index;
                if index + 1 < args.len() && !args[index + 1].starts_with('-') {
                    index += 1;
                    state.table_name.clone_from(&args[index]);
                }
                changed = true;
                index += 1;
                continue;
            }
            mode_error(
                location,
                line,
                args,
                index,
                "unknown mode",
                Some("Use \".help .mode\" for more info"),
            );
            return false;
        }

        match option {
            "align" => {
                let Some(value) = next_arg(args, &mut index) else {
                    return missing_mode_arg(location, line, args, index);
                };
                let mut align = Vec::new();
                let mut bad = false;
                for c in value.chars() {
                    match c {
                        'l' | 'L' => align.push(Align::Left),
                        'c' | 'C' => align.push(Align::Center),
                        'r' | 'R' => align.push(Align::Right),
                        _ => {
                            align.push(Align::Auto);
                            bad = true;
                        }
                    }
                }
                state.align = align;
                changed = true;
                if bad {
                    mode_error(
                        location,
                        line,
                        args,
                        index,
                        "bad alignment string",
                        Some("Should contain only characters L, C, and R."),
                    );
                    return false;
                }
            }
            "blob" | "blob-quote" => {
                let Some(value) = next_arg(args, &mut index) else {
                    return missing_mode_arg(location, line, args, index);
                };
                match value.as_str() {
                    "auto" => state.blob = BlobEncoding::Auto,
                    "text" => state.blob = BlobEncoding::Text,
                    "sql" => state.blob = BlobEncoding::Sql,
                    "hex" => state.blob = BlobEncoding::Hex,
                    "tcl" => state.blob = BlobEncoding::Tcl,
                    "json" => state.blob = BlobEncoding::Json,
                    "size" => state.blob = BlobEncoding::Size,
                    _ => {
                        mode_error(
                            location,
                            line,
                            args,
                            index,
                            "unknown blob format",
                            Some("should be auto, text, sql, hex, tcl, json, or size"),
                        );
                        changed = true;
                        index += 1;
                        continue;
                    }
                }
                changed = true;
            }
            "border" => {
                let Some(value) = next_arg(args, &mut index) else {
                    return missing_mode_arg(location, line, args, index);
                };
                match value.as_str() {
                    "auto" => state.border = Border::Auto,
                    "off" => state.border = Border::Off,
                    "on" => state.border = Border::On,
                    _ => {
                        mode_error(
                            location,
                            line,
                            args,
                            index,
                            "unknown border",
                            Some("should be auto, off, or on"),
                        );
                        changed = true;
                        index += 1;
                        continue;
                    }
                }
                changed = true;
            }
            "charlimit" | "linelimit" | "titlelimit" | "multiinsert" => {
                let Some(value) = next_arg(args, &mut index) else {
                    return missing_mode_arg(location, line, args, index);
                };
                let number = crate_integer(&value);
                match option {
                    "charlimit" => state.char_limit = clamp_i32(number),
                    "linelimit" => state.line_limit = clamp_16(number),
                    "titlelimit" => state.title_limit = clamp_16(number),
                    _ => state.multi_insert = clamp_i32(number) as u32,
                }
                changed = true;
            }
            "tablename" | "rowsep" | "colsep" | "null" | "nullvalue" => {
                let Some(value) = next_arg(args, &mut index) else {
                    return missing_mode_arg(location, line, args, index);
                };
                match option {
                    "tablename" => state.table_name.clone_from(&value),
                    "rowsep" => {
                        state.row_separator.clone_from(&value);
                        state.row_separator_null = false;
                    }
                    "colsep" => {
                        state.col_separator.clone_from(&value);
                        state.col_separator_null = false;
                    }
                    _ => state.nullvalue.clone_from(&value),
                }
                changed = true;
            }
            "escape" => {
                let Some(value) = next_arg(args, &mut index) else {
                    return missing_mode_arg(location, line, args, index);
                };
                match value.as_str() {
                    "auto" => state.escape = Escape::Auto,
                    "off" => state.escape = Escape::Off,
                    "ascii" => state.escape = Escape::Ascii,
                    "symbol" => state.escape = Escape::Symbol,
                    _ => {
                        mode_error(
                            location,
                            line,
                            args,
                            index,
                            "unknown escape type",
                            Some("should be auto, off, ascii, or symbol"),
                        );
                        return false;
                    }
                }
                changed = true;
            }
            "limits" => {
                let Some(value) = next_arg(args, &mut index) else {
                    return missing_mode_arg(location, line, args, index);
                };
                if !apply_limits(state, &value) {
                    mode_error(
                        location,
                        line,
                        args,
                        index,
                        "bad argument",
                        Some(
                            "Should be \"on\" or \"off\" or \"L,C,T\" where L, C, and T are unsigned integers",
                        ),
                    );
                    return false;
                }
                changed = true;
            }
            "list" => {
                let mut list = String::from("available modes:");
                for info in &MODE_INFO {
                    list.push(' ');
                    list.push_str(info.name);
                }
                for (tag, _) in tags.iter() {
                    list.push(' ');
                    list.push_str(tag);
                }
                list.push_str(" batch tty\n");
                write_stdout(list.as_bytes());
                changed = true;
            }
            "once" => {
                if once_saved.is_none() {
                    *once_saved = Some(state.clone());
                }
            }
            "noquote" => {
                state.text = TextEncoding::Plain;
                state.blob = BlobEncoding::Auto;
                changed = true;
            }
            "header" | "titles" | "title" => {
                let Some(value) = next_arg(args, &mut index) else {
                    return missing_mode_arg(location, line, args, index);
                };
                if !apply_titles(state, &value) {
                    mode_error(
                        location,
                        line,
                        args,
                        index,
                        "bad --titles value",
                        Some(
                            "should be off, on, always, auto, plain, sql, csv, html, tcl, or json",
                        ),
                    );
                    return false;
                }
                changed = true;
            }
            "noheader" => {
                state.header_override = false;
                state.titles = Titles::No;
                changed = true;
            }
            "quote" => {
                let next = args.get(index + 1);
                let quote_known = next.is_some_and(|value| {
                    matches!(
                        value.as_str(),
                        "off"
                            | "on"
                            | "sql"
                            | "csv"
                            | "html"
                            | "tcl"
                            | "json"
                            | "relaxed"
                            | "no"
                            | "yes"
                            | "0"
                            | "1"
                    )
                });
                if quote_known {
                    index += 1;
                    let value = &args[index];
                    match value.as_str() {
                        "off" | "no" | "0" => state.text = TextEncoding::Plain,
                        "on" | "yes" | "1" => {
                            "NULL".clone_into(&mut state.nullvalue);
                            state.text = TextEncoding::Sql;
                        }
                        "sql" => state.text = TextEncoding::Sql,
                        "csv" => state.text = TextEncoding::Csv,
                        "html" => state.text = TextEncoding::Html,
                        "tcl" => state.text = TextEncoding::Tcl,
                        "json" => state.text = TextEncoding::Json,
                        "relaxed" => state.text = TextEncoding::Relaxed,
                        _ => {}
                    }
                } else if let Some(zq) = next
                    && !zq.starts_with('-')
                    && (mode_index > 0 || !mode_name_exists(state, tags, zq))
                {
                    mode_error(
                        location,
                        line,
                        args,
                        index + 1,
                        "unknown",
                        Some("should be off, on, sql, csv, html, tcl, json, or relaxed"),
                    );
                    return false;
                } else {
                    // Legacy: a --quote with no quoting keyword turns on SQL quoting.
                    "NULL".clone_into(&mut state.nullvalue);
                    state.text = TextEncoding::Sql;
                }
                changed = true;
            }
            "html" => {
                // Compatibility alias for SQL quote with HTML escaping.
                let consumed = args.get(index + 1).is_some_and(|value| {
                    matches!(value.as_str(), "off" | "no" | "0" | "on" | "yes" | "1")
                });
                if consumed {
                    index += 1;
                    if matches!(args[index].as_str(), "off" | "no" | "0") {
                        state.text = TextEncoding::Plain;
                    } else {
                        state.text = TextEncoding::Html;
                    }
                } else {
                    state.text = TextEncoding::Html;
                }
                changed = true;
            }
            "ifmt" | "fpfmt" => {
                let Some(value) = next_arg(args, &mut index) else {
                    return missing_mode_arg(location, line, args, index);
                };
                let wanted = if option == "ifmt" { 1 } else { 2 };
                if value.is_empty() || value == "auto" {
                    if option == "ifmt" {
                        state.ifmt = None;
                    } else {
                        state.fpfmt = None;
                    }
                } else if check_format(&value) != wanted {
                    mode_error(
                        location,
                        line,
                        args,
                        index,
                        if wanted == 1 {
                            "not a valid integer format"
                        } else {
                            "not a valid floating-point format"
                        },
                        None,
                    );
                    return false;
                } else if option == "ifmt" {
                    state.ifmt = Some(value);
                } else {
                    state.fpfmt = Some(value);
                }
                changed = true;
            }
            "reset" => {
                let mode = state.mode;
                *state = ModeState::default();
                state.col_separator.clear();
                state.row_separator.clear();
                state.col_separator_null = true;
                state.row_separator_null = true;
                state.apply_mode(mode);
                changed = true;
            }
            "rowcount" => {
                let Some(value) = next_arg(args, &mut index) else {
                    return missing_mode_arg(location, line, args, index);
                };
                state.row_count = boolean_value(&value);
                changed = true;
            }
            "screenwidth" | "sw" => {
                let Some(value) = next_arg(args, &mut index) else {
                    return missing_mode_arg(location, line, args, index);
                };
                if value == "off" {
                    state.auto_screen_width = false;
                    state.screen_width = 0;
                } else if value == "auto" {
                    state.auto_screen_width = true;
                } else {
                    state.auto_screen_width = false;
                    let width = crate_integer(&value).clamp(0, i64::from(MAX_WIDTH)) as i32;
                    state.screen_width = width;
                }
                changed = true;
            }
            "tag" => {
                let Some(value) = next_arg(args, &mut index) else {
                    return missing_mode_arg(location, line, args, index);
                };
                if value.is_empty() || value.starts_with('-') {
                    mode_error(location, line, args, index, "invalid mode tag", None);
                    return false;
                }
                if mode_name_exists(state, tags, &value) {
                    mode_error(location, line, args, index, "mode already exists", None);
                    return false;
                }
                if tags.len() >= 25 {
                    mode_error(
                        location,
                        line,
                        args,
                        index - 1,
                        "cannot add more modes",
                        None,
                    );
                    return false;
                }
                tags.push((value, state.clone()));
                changed = true;
            }
            "textjsonb" => {
                let Some(value) = next_arg(args, &mut index) else {
                    return missing_mode_arg(location, line, args, index);
                };
                state.text_jsonb = Some(boolean_value(&value));
                changed = true;
            }
            "widths" | "width" => {
                let Some(value) = next_arg(args, &mut index) else {
                    return missing_mode_arg(location, line, args, index);
                };
                match parse_widths(&value) {
                    Ok(widths) => state.widths = widths,
                    Err(WidthError::TooBig) => {
                        let message = format!("{location} Maximum column width is {MAX_WIDTH}");
                        crate::report_cli_error(&message);
                        return false;
                    }
                    Err(WidthError::Syntax) => {
                        let message =
                            format!("{location} should be a comma-separated list if integers");
                        crate::report_cli_error(&message);
                        return false;
                    }
                }
                changed = true;
            }
            "wrap" => {
                let Some(value) = next_arg(args, &mut index) else {
                    return missing_mode_arg(location, line, args, index);
                };
                state.wrap =
                    crate_integer(&value).clamp(-i64::from(MAX_WIDTH), i64::from(MAX_WIDTH)) as i32;
                changed = true;
            }
            "ww" => {
                state.word_wrap = WordWrap::On;
                changed = true;
            }
            "wordwrap" => {
                let Some(value) = next_arg(args, &mut index) else {
                    return missing_mode_arg(location, line, args, index);
                };
                state.word_wrap = if boolean_value(&value) {
                    WordWrap::On
                } else {
                    WordWrap::Off
                };
                changed = true;
            }
            "v" | "verbose" => verbose = true,
            _ if is_option => {
                mode_error(
                    location,
                    line,
                    args,
                    index,
                    "bad option",
                    Some("Use \".help .mode\" for more info"),
                );
                return false;
            }
            _ => {
                let brief = if mode_index > 0 {
                    "bad argument"
                } else {
                    "unknown mode"
                };
                mode_error(
                    location,
                    line,
                    args,
                    index,
                    brief,
                    Some("Use \".help .mode\" for more info"),
                );
                return false;
            }
        }
        index += 1;
    }

    if !changed || verbose {
        let description = state.describe(verbose, once_saved.is_some());
        write_stdout(format!(".mode {description}\n").as_bytes());
    }
    true
}

fn next_arg(args: &[String], index: &mut usize) -> Option<String> {
    if *index + 1 >= args.len() {
        return None;
    }
    *index += 1;
    Some(args[*index].clone())
}

fn missing_mode_arg(location: &str, line: &str, args: &[String], index: usize) -> bool {
    mode_error(location, line, args, index, "missing argument", None);
    false
}

fn mode_name_exists(_state: &ModeState, tags: &[(String, ModeState)], name: &str) -> bool {
    name == "batch"
        || name == "tty"
        || Mode::parse_builtin(name).is_some()
        || tags.iter().any(|(tag, _)| tag == name)
}

fn apply_titles(state: &mut ModeState, value: &str) -> bool {
    state.header_override = false;
    match value {
        "off" => state.titles = Titles::No,
        "on" => state.titles = Titles::Yes,
        "always" => state.titles = Titles::Always,
        "auto" => {
            state.title_encoding = state.info().title;
            state.titles = state.info().titles.unwrap_or(Titles::No);
        }
        "plain" => set_title_encoding(state, TextEncoding::Plain),
        "sql" => set_title_encoding(state, TextEncoding::Sql),
        "csv" => set_title_encoding(state, TextEncoding::Csv),
        "html" => set_title_encoding(state, TextEncoding::Html),
        "tcl" => set_title_encoding(state, TextEncoding::Tcl),
        "json" => set_title_encoding(state, TextEncoding::Json),
        _ => return false,
    }
    true
}

fn set_title_encoding(state: &mut ModeState, encoding: TextEncoding) {
    state.title_encoding = encoding;
    if state.titles == Titles::No {
        state.titles = Titles::Always;
    }
}

fn apply_limits(state: &mut ModeState, value: &str) -> bool {
    match value {
        "on" => {
            state.line_limit = DFLT_LINE_LIMIT;
            state.char_limit = DFLT_CHAR_LIMIT;
            state.title_limit = DFLT_TITLE_LIMIT;
            true
        }
        "off" => {
            state.line_limit = 0;
            state.char_limit = 0;
            state.title_limit = 0;
            true
        }
        _ => {
            let parts: Vec<&str> = value.split(',').collect();
            if parts.len() < 2 || parts.len() > 3 {
                return false;
            }
            let mut numbers = [0i64; 3];
            for (index, part) in parts.iter().enumerate() {
                let Ok(number) = part.parse::<i64>() else {
                    return false;
                };
                if number < 0 {
                    return false;
                }
                numbers[index] = number;
            }
            state.line_limit = clamp_16(numbers[0]);
            state.char_limit = clamp_i32(numbers[1]);
            if parts.len() == 3 {
                state.title_limit = clamp_16(numbers[2]);
            }
            true
        }
    }
}

fn clamp_16(value: i64) -> i32 {
    value.clamp(0, 0x7fff) as i32
}

fn clamp_i32(value: i64) -> i32 {
    value.clamp(0, i64::from(i32::MAX)) as i32
}

fn crate_integer(text: &str) -> i64 {
    shell_integer(text).unwrap_or(0)
}

enum WidthError {
    TooBig,
    Syntax,
}

fn parse_widths(value: &str) -> Result<Vec<i32>, WidthError> {
    let chars: Vec<char> = value.chars().collect();
    let mut index = 0usize;
    while index < chars.len() && chars[index].is_whitespace() {
        index += 1;
    }
    let mut widths = Vec::new();
    while index < chars.len() {
        let negative =
            chars[index] == '-' && index + 1 < chars.len() && chars[index + 1].is_ascii_digit();
        if negative {
            index += 1;
        }
        let mut width = 0i64;
        let mut digits = 0usize;
        while index < chars.len() && chars[index].is_ascii_digit() {
            width = width * 10 + i64::from(chars[index].to_digit(10).unwrap());
            if width > i64::from(MAX_WIDTH) {
                return Err(WidthError::TooBig);
            }
            digits += 1;
            index += 1;
        }
        if digits == 0 {
            return Err(WidthError::Syntax);
        }
        widths.push(if negative {
            -(width as i32)
        } else {
            width as i32
        });
        if index < chars.len() && chars[index] == ',' {
            index += 1;
        }
        while index < chars.len() && chars[index].is_whitespace() {
            index += 1;
        }
    }
    Ok(widths)
}

/// Supports the printf-style integer/float format strings accepted by
/// SQLite's `sqlite3_qrf_ckformat()`.
fn check_format(format: &str) -> u8 {
    let Some(rest) = format.strip_prefix('%') else {
        return 0;
    };
    let bytes = rest.as_bytes();
    let mut index = 0;
    while index < bytes.len() && b"+-,#0".contains(&bytes[index]) {
        index += 1;
    }
    if index > 5 {
        return 0;
    }
    if index < bytes.len() && (b'1'..=b'9').contains(&bytes[index]) {
        let start = index;
        while index < bytes.len() && bytes[index].is_ascii_digit() {
            index += 1;
        }
        if index - start > 3 {
            return 0;
        }
    }
    if index < bytes.len() && bytes[index] == b'.' {
        index += 1;
        let start = index;
        while index < bytes.len() && bytes[index].is_ascii_digit() {
            index += 1;
        }
        if index - start > 3 {
            return 0;
        }
    }
    let tail = &bytes[index..];
    if tail.len() == 1 && b"eEgGf".contains(&tail[0]) {
        return 2;
    }
    if tail.len() == 1 && b"dxXo".contains(&tail[0]) {
        return 1;
    }
    0
}

fn mode_error(
    location: &str,
    line: &str,
    args: &[String],
    index: usize,
    brief: &str,
    detail: Option<&str>,
) {
    let mut message = String::new();
    if index < args.len() {
        let _ = writeln!(message, "{location} {line}");
        let offset = argument_offset(line, args, index);
        let prompt = brief.len() + 5;
        if offset > prompt {
            let _ = writeln!(
                message,
                "{location} {}{brief} ---^",
                " ".repeat(1 + offset - prompt)
            );
        } else {
            let _ = writeln!(message, "{location} {}^--- {brief}", " ".repeat(offset));
        }
    }
    if let Some(detail) = detail {
        let _ = writeln!(message, "{location} {detail}");
    }
    while message.ends_with('\n') {
        message.pop();
    }
    crate::report_cli_error(&message);
}

fn argument_offset(line: &str, args: &[String], index: usize) -> usize {
    // Find the starting byte of the indexed argument in the original line,
    // matching the shell's recorded aiOfst[] argument offsets.
    let bytes = line.as_bytes();
    let mut offset = 0usize;
    for token in 0..=index.min(args.len().saturating_sub(1)) {
        while offset < bytes.len() && bytes[offset].is_ascii_whitespace() {
            offset += 1;
        }
        if token == index {
            return offset;
        }
        let mut quote = 0u8;
        while offset < bytes.len() {
            let byte = bytes[offset];
            if quote != 0 {
                if byte == quote {
                    quote = 0;
                }
                offset += 1;
            } else if byte == b'\'' || byte == b'"' {
                quote = byte;
                offset += 1;
            } else if byte.is_ascii_whitespace() {
                break;
            } else {
                offset += 1;
            }
        }
    }
    line.len()
}

// ===========================================================================
// Rendering

#[derive(Clone, Copy, PartialEq, Eq)]
enum BlobRender {
    Text,
    Csv,
    Sql,
    Hex,
    Tcl,
    Json,
    Size,
    HtmlText,
}

struct Encoder<'a> {
    text: TextEncoding,
    escape: Escape,
    col_separator: &'a str,
    null: &'a str,
    blob: BlobRender,
    ifmt: Option<&'a str>,
    fpfmt: Option<&'a str>,
}

impl<'a> Encoder<'a> {
    fn new(state: &'a ModeState) -> Self {
        let text = state.effective_text();
        let style = state.info().style;
        let blob = match state.blob {
            BlobEncoding::Auto => {
                if style == Style::Html {
                    BlobRender::HtmlText
                } else {
                    match text {
                        TextEncoding::Sql | TextEncoding::Relaxed => BlobRender::Sql,
                        TextEncoding::Json => BlobRender::Json,
                        TextEncoding::Csv => BlobRender::Csv,
                        TextEncoding::Html | TextEncoding::Plain | TextEncoding::Tcl => {
                            BlobRender::Text
                        }
                    }
                }
            }
            BlobEncoding::Text => {
                if text == TextEncoding::Csv {
                    BlobRender::Csv
                } else {
                    BlobRender::Text
                }
            }
            BlobEncoding::Sql => BlobRender::Sql,
            BlobEncoding::Hex => BlobRender::Hex,
            BlobEncoding::Tcl => BlobRender::Tcl,
            BlobEncoding::Json => BlobRender::Json,
            BlobEncoding::Size => BlobRender::Size,
        };
        let null = match state.info().style {
            Style::Json | Style::JObject => "null",
            Style::Insert => "NULL",
            _ => state.nullvalue.as_str(),
        };
        Self {
            text,
            escape: state.effective_escape(),
            col_separator: state.effective_col_separator(),
            null,
            blob,
            ifmt: state.ifmt.as_deref(),
            fpfmt: state.fpfmt.as_deref(),
        }
    }

    fn encode_text_into(&self, out: &mut Vec<u8>, text: &str, encoding: TextEncoding) {
        let bytes = text.as_bytes();
        if encoding == TextEncoding::Plain {
            append_plain_text(out, bytes, self.escape);
            return;
        }
        let bytes = &bytes[..c_string_len(bytes)];
        let start = out.len();
        match encoding {
            TextEncoding::Plain => {}
            TextEncoding::Sql => {
                let text = String::from_utf8_lossy(bytes);
                let quoted = sql_quote_text(&text, self.escape == Escape::Off);
                out.extend_from_slice(quoted.as_bytes());
            }
            TextEncoding::Csv => {
                csv_quote_text(out, bytes, self.col_separator);
            }
            TextEncoding::Html => {
                html_encode(out, bytes);
            }
            TextEncoding::Tcl => tcl_text(out, bytes),
            TextEncoding::Json => json_text(out, bytes),
            TextEncoding::Relaxed => {
                if relaxed_ok(bytes, self.null) {
                    out.extend_from_slice(bytes);
                } else {
                    let text = String::from_utf8_lossy(bytes);
                    let quoted = sql_quote_text(&text, self.escape == Escape::Off);
                    out.extend_from_slice(quoted.as_bytes());
                }
            }
        }
        if self.escape != Escape::Off {
            escape_control_in_place(out, start, self.escape);
        }
    }

    fn append_blob(&self, out: &mut Vec<u8>, bytes: &[u8]) {
        let start = out.len();
        match self.blob {
            BlobRender::Text => out.extend_from_slice(bytes),
            BlobRender::Csv => csv_quote_blob(out, bytes, self.col_separator),
            BlobRender::Sql => {
                out.extend_from_slice(b"x'");
                push_hex(out, bytes);
                out.push(b'\'');
            }
            BlobRender::Hex => push_hex(out, bytes),
            BlobRender::Tcl => {
                out.push(b'"');
                for &byte in bytes {
                    out.push(b'\\');
                    out.push(b'0' + ((byte >> 6) & 3));
                    out.push(b'0' + ((byte >> 3) & 7));
                    out.push(b'0' + (byte & 7));
                }
                out.push(b'"');
            }
            BlobRender::Json => {
                out.push(b'"');
                for &byte in bytes {
                    out.extend_from_slice(b"\\u00");
                    push_hex(out, &[byte]);
                }
                out.push(b'"');
            }
            BlobRender::Size => {
                out.extend_from_slice(b"(");
                push_u64(out, bytes.len() as u64);
                out.extend_from_slice(b"-byte blob)");
            }
            BlobRender::HtmlText => {
                let len = c_string_len(bytes);
                html_encode(out, &bytes[..len]);
            }
        }
        if self.escape != Escape::Off {
            escape_control_in_place(out, start, self.escape);
        }
    }

    #[inline]
    fn append_value(&self, out: &mut Vec<u8>, value: &Value, char_limit: i32) {
        let start = if char_limit > 0 { out.len() } else { 0 };
        match value {
            Value::Null => {
                if self.text == TextEncoding::Html {
                    html_encode(out, self.null.as_bytes());
                } else {
                    out.extend_from_slice(self.null.as_bytes());
                }
            }
            Value::Integer(number) => {
                if let Some(format) = self.ifmt {
                    out.extend_from_slice(format_integer(*number, Some(format)).as_bytes());
                } else {
                    push_i64(out, *number);
                }
            }
            Value::Real(number) => {
                out.extend_from_slice(format_real(*number, self.fpfmt, self.text).as_bytes());
            }
            Value::Text(text) => self.encode_text_into(out, text, self.text),
            Value::Blob(bytes) => self.append_blob(out, bytes),
        }
        if char_limit > 0 && out.len() - start > char_limit as usize {
            let limited = limit_chars(&out[start..], char_limit);
            out.truncate(start);
            out.extend_from_slice(&limited);
        }
    }
}

fn spaces(out: &mut Vec<u8>, count: usize) {
    out.resize(out.len() + count, b' ');
}

fn c_string_len(bytes: &[u8]) -> usize {
    // CStr uses the standard library's optimized NUL search without requiring
    // the input to be UTF-8 or to contain a terminator.
    std::ffi::CStr::from_bytes_until_nul(bytes).map_or(bytes.len(), |text| text.to_bytes().len())
}

/// Appends decimal digits of `number` using a stack buffer.
fn push_u64(out: &mut Vec<u8>, mut number: u64) {
    if number == 0 {
        out.push(b'0');
        return;
    }
    let mut buffer = [0u8; 20];
    let mut position = buffer.len();
    while number != 0 {
        position -= 1;
        buffer[position] = b'0' + (number % 10) as u8;
        number /= 10;
    }
    out.extend_from_slice(&buffer[position..]);
}

/// Appends decimal digits of a signed integer using a stack buffer.
fn push_i64(out: &mut Vec<u8>, number: i64) {
    if number < 0 {
        out.push(b'-');
        push_u64(out, number.unsigned_abs());
    } else {
        push_u64(out, number as u64);
    }
}

/// Finds the first byte below 0x20, checking eight bytes at a time.
///
/// A byte below 0x20 borrows when 0x20 is subtracted from its lane; masking
/// with the original bytes' high bits ignores bytes at or above 0x80, which
/// can never be control bytes.
#[inline]
fn first_control_byte(bytes: &[u8]) -> Option<usize> {
    let (chunks, remainder) = bytes.as_chunks::<8>();
    let mut offset = 0usize;
    for chunk in chunks {
        let word = u64::from_ne_bytes(*chunk);
        if (word.wrapping_sub(0x2020_2020_2020_2020) & !word & 0x8080_8080_8080_8080) != 0 {
            return chunk
                .iter()
                .position(|&byte| byte <= 0x1f)
                .map(|position| offset + position);
        }
        offset += 8;
    }
    remainder
        .iter()
        .position(|&byte| byte <= 0x1f)
        .map(|position| offset + position)
}

/// Appends text for the plain text encoding: truncates at the first NUL and
/// escapes control bytes in a single pass over the bytes.
#[inline]
fn append_plain_text(out: &mut Vec<u8>, bytes: &[u8], escape: Escape) {
    if escape == Escape::Off {
        let len = c_string_len(bytes);
        out.extend_from_slice(&bytes[..len]);
        return;
    }
    // Most text has no control bytes: find the first one once, then copy the
    // whole slice in one go.
    let Some(first_control) = first_control_byte(bytes) else {
        out.extend_from_slice(bytes);
        return;
    };
    append_plain_text_escaped(out, bytes, first_control, escape);
}

/// The uncommon control-byte path of [`append_plain_text`].
#[cold]
#[inline(never)]
fn append_plain_text_escaped(
    out: &mut Vec<u8>,
    bytes: &[u8],
    first_control: usize,
    escape: Escape,
) {
    if first_control > 0 {
        out.extend_from_slice(&bytes[..first_control]);
    }
    let mut index = first_control;
    while index < bytes.len() {
        let byte = bytes[index];
        if byte == 0 {
            return;
        }
        let keep = byte > 0x1f
            || byte == b'\t'
            || byte == b'\n'
            || (byte == b'\r' && bytes.get(index + 1) == Some(&b'\n'));
        if keep {
            let start = index;
            index += 1;
            while index < bytes.len() {
                let next = bytes[index];
                if next <= 0x1f
                    && next != b'\t'
                    && next != b'\n'
                    && !(next == b'\r' && bytes.get(index + 1) == Some(&b'\n'))
                {
                    break;
                }
                index += 1;
            }
            out.extend_from_slice(&bytes[start..index]);
            continue;
        }
        if escape == Escape::Symbol {
            out.extend_from_slice(&[0xe2, 0x90, 0x80 + byte]);
        } else {
            out.push(b'^');
            out.push(0x40 + byte);
        }
        index += 1;
    }
}

fn push_hex(out: &mut Vec<u8>, bytes: &[u8]) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for &byte in bytes {
        out.push(HEX[usize::from(byte >> 4)]);
        out.push(HEX[usize::from(byte & 0xf)]);
    }
}

fn html_encode(out: &mut Vec<u8>, bytes: &[u8]) {
    for &byte in bytes {
        match byte {
            b'>' => out.extend_from_slice(b"&gt;"),
            b'&' => out.extend_from_slice(b"&amp;"),
            b'<' => out.extend_from_slice(b"&lt;"),
            b'"' => out.extend_from_slice(b"&quot;"),
            b'\'' => out.extend_from_slice(b"&#39;"),
            _ => out.push(byte),
        }
    }
}

fn tcl_text(out: &mut Vec<u8>, bytes: &[u8]) {
    out.push(b'"');
    quoted_text(out, bytes, false);
    out.push(b'"');
}

fn json_text(out: &mut Vec<u8>, bytes: &[u8]) {
    out.push(b'"');
    quoted_text(out, bytes, true);
    out.push(b'"');
}

fn quoted_text(out: &mut Vec<u8>, bytes: &[u8], json: bool) {
    for &byte in bytes {
        match byte {
            b'"' => out.extend_from_slice(b"\\\""),
            b'\\' => out.extend_from_slice(b"\\\\"),
            0x08 => out.extend_from_slice(b"\\b"),
            0x0c => out.extend_from_slice(b"\\f"),
            b'\n' => out.extend_from_slice(b"\\n"),
            b'\r' => out.extend_from_slice(b"\\r"),
            b'\t' => out.extend_from_slice(b"\\t"),
            byte if byte < 0x20 => {
                if json {
                    out.extend_from_slice(b"\\u00");
                    push_hex(out, &[byte]);
                } else {
                    out.push(b'\\');
                    out.push(b'0' + ((byte >> 6) & 3));
                    out.push(b'0' + ((byte >> 3) & 7));
                    out.push(b'0' + (byte & 7));
                }
            }
            byte => out.push(byte),
        }
    }
}

fn sql_quote_text(text: &str, escape_off: bool) -> String {
    if escape_off {
        return format!("'{}'", text.replace('\'', "''"));
    }
    crate::quote_text(text)
}

fn csv_needs_quote(byte: u8) -> bool {
    byte <= 0x20 || byte == b'"' || byte == b'\'' || byte == 0x7f || byte >= 0x80
}

fn csv_quote_text(out: &mut Vec<u8>, bytes: &[u8], col_sep: &str) {
    let needs = bytes.is_empty()
        || bytes.iter().any(|byte| csv_needs_quote(*byte))
        || String::from_utf8_lossy(bytes).contains(col_sep);
    if needs {
        out.push(b'"');
        for &byte in bytes {
            if byte == b'"' {
                out.push(b'"');
            }
            out.push(byte);
        }
        out.push(b'"');
    } else {
        out.extend_from_slice(bytes);
    }
}

fn csv_quote_blob(out: &mut Vec<u8>, bytes: &[u8], col_sep: &str) {
    let sep = col_sep.as_bytes();
    let contains_sep = if sep.is_empty() {
        !bytes.is_empty()
    } else {
        bytes.windows(sep.len()).any(|window| window == sep)
    };
    let needs = bytes.iter().any(|byte| csv_needs_quote(*byte)) || contains_sep;
    if needs {
        out.push(b'"');
        for &byte in bytes {
            if byte == b'"' {
                out.push(b'"');
            }
            out.push(byte);
        }
        out.push(b'"');
    } else {
        out.extend_from_slice(bytes);
    }
}

fn is_ascii_space_char(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0B' | '\x0C')
}

fn relaxed_ok(bytes: &[u8], null: &str) -> bool {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return false;
    };
    if text.starts_with('\'') || text.starts_with(is_ascii_space_char) {
        return false;
    }
    if text.is_empty() {
        return !null.is_empty();
    }
    if text.ends_with('\'') || text.ends_with(is_ascii_space_char) {
        return false;
    }
    if text == null {
        return false;
    }
    let rest = text.strip_prefix(['-', '+']).unwrap_or(text);
    if rest == "Inf" {
        return false;
    }
    if let Some(hex) = rest.strip_prefix("0x").or_else(|| rest.strip_prefix("0X")) {
        let digits = hex.bytes().take_while(u8::is_ascii_hexdigit).count();
        return digits == 0 || digits != hex.len();
    }
    let bytes = rest.as_bytes();
    let mut index = 0usize;
    if bytes.first() == Some(&b'.') && bytes.get(1).is_some_and(u8::is_ascii_digit) {
        index += 1;
    } else if bytes.first().is_none_or(|byte| !byte.is_ascii_digit()) {
        return true;
    } else {
        while bytes.get(index).is_some_and(u8::is_ascii_digit) {
            index += 1;
        }
        if bytes.get(index) == Some(&b'.') {
            index += 1;
        }
    }
    while bytes.get(index).is_some_and(u8::is_ascii_digit) {
        index += 1;
    }
    if index == bytes.len() {
        return false;
    }
    if matches!(bytes.get(index), Some(b'e' | b'E')) {
        index += 1;
        if matches!(bytes.get(index), Some(b'+' | b'-')) {
            index += 1;
        }
        if !bytes.get(index).is_some_and(u8::is_ascii_digit) {
            return true;
        }
        index += 1;
        while bytes.get(index).is_some_and(u8::is_ascii_digit) {
            index += 1;
        }
    }
    index != bytes.len()
}

fn escape_control(bytes: &[u8], escape: Escape) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        let keep = byte > 0x1f
            || byte == b'\t'
            || byte == b'\n'
            || (byte == b'\r' && bytes.get(index + 1) == Some(&b'\n'));
        if keep {
            out.push(byte);
        } else if escape == Escape::Symbol {
            out.extend_from_slice(&[0xe2, 0x90, 0x80 + byte]);
        } else {
            out.push(b'^');
            out.push(0x40 + byte);
        }
        index += 1;
    }
    out
}

/// Escapes control bytes in `out[start..]` in place, leaving the buffer
/// untouched when there is nothing to escape (the common case).
fn escape_control_in_place(out: &mut Vec<u8>, start: usize, escape: Escape) {
    let bytes = &out[start..];
    let needs_escape = bytes.iter().enumerate().any(|(index, &byte)| {
        !(byte > 0x1f
            || byte == b'\t'
            || byte == b'\n'
            || (byte == b'\r' && bytes.get(index + 1) == Some(&b'\n')))
    });
    if !needs_escape {
        return;
    }
    let escaped = escape_control(bytes, escape);
    out.truncate(start);
    out.extend_from_slice(&escaped);
}

fn format_integer(number: i64, format: Option<&str>) -> String {
    let Some(format) = format else {
        return number.to_string();
    };
    if check_format(format) != 1 {
        return number.to_string();
    }
    format_printf_int(number, format).unwrap_or_else(|| number.to_string())
}

fn format_real(number: f64, format: Option<&str>, text: TextEncoding) -> String {
    if number.is_nan() {
        return if matches!(text, TextEncoding::Json | TextEncoding::Sql) {
            "null".to_owned()
        } else {
            Value::Real(number).to_cli_string()
        };
    }
    if number.is_infinite() && matches!(text, TextEncoding::Json | TextEncoding::Sql) {
        return if number > 0.0 {
            "9.0e+999".to_owned()
        } else {
            "-9.0e+999".to_owned()
        };
    }
    if let Some(format) = format
        && check_format(format) == 2
        && let Some(rendered) = format_printf_float(number, format)
    {
        return rendered;
    }
    Value::Real(number).to_cli_string()
}

fn format_printf_int(number: i64, format: &str) -> Option<String> {
    let chars: Vec<char> = format[1..].chars().collect();
    let mut index = 0usize;
    let mut left = false;
    let mut plus = false;
    let mut space = false;
    let mut alt = false;
    let mut zero = false;
    while index < chars.len() {
        match chars[index] {
            '-' => left = true,
            '+' => plus = true,
            ' ' => space = true,
            '#' => alt = true,
            '0' => zero = true,
            _ => break,
        }
        index += 1;
    }
    let mut width = 0usize;
    let start = index;
    while index < chars.len() && chars[index].is_ascii_digit() {
        index += 1;
    }
    if index > start {
        let digits: String = chars[start..index].iter().collect();
        width = digits.parse().ok()?;
    }
    let mut precision = None;
    if index < chars.len() && chars[index] == '.' {
        index += 1;
        let start = index;
        while index < chars.len() && chars[index].is_ascii_digit() {
            index += 1;
        }
        let digits: String = chars[start..index].iter().collect();
        precision = Some(digits.parse::<usize>().ok()?);
    }
    let conversion = *chars.get(index)?;
    let mut digits = match conversion {
        'd' => number.unsigned_abs().to_string(),
        'x' => format!("{:x}", number.unsigned_abs()),
        'X' => format!("{:X}", number.unsigned_abs()),
        'o' => format!("{:o}", number.unsigned_abs()),
        _ => return None,
    };
    if conversion == 'd' {
        if let Some(precision) = precision
            && digits.len() < precision
        {
            digits = format!("{digits:0>precision$}");
        }
    } else if alt {
        let prefix = match conversion {
            'x' => "0x",
            'X' => "0X",
            _ => "0",
        };
        digits = format!("{prefix}{digits}");
    }
    let sign = if number < 0 {
        "-"
    } else if plus {
        "+"
    } else if space {
        " "
    } else {
        ""
    };
    let length = sign.len() + digits.len();
    if width > length {
        let padding = width - length;
        if left {
            Some(format!("{sign}{digits}{}", " ".repeat(padding)))
        } else if zero {
            Some(format!("{sign}{}{digits}", "0".repeat(padding)))
        } else {
            Some(format!("{}{sign}{digits}", " ".repeat(padding)))
        }
    } else {
        Some(format!("{sign}{digits}"))
    }
}

fn format_printf_float(number: f64, format: &str) -> Option<String> {
    let spec = &format[1..];
    let mut left = false;
    let mut plus = false;
    let mut space = false;
    let mut zero = false;
    let mut width = 0usize;
    let mut precision = 6usize;
    let mut conversion = 'f';
    let mut chars = spec.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '-' => left = true,
            '+' => plus = true,
            ' ' => space = true,
            '0' => zero = true,
            '#' => {}
            '1'..='9' => {
                let mut digits = String::from(c);
                while chars.peek().is_some_and(char::is_ascii_digit) {
                    digits.push(chars.next().unwrap());
                }
                width = digits.parse().ok()?;
            }
            '.' => {
                let mut digits = String::new();
                while chars.peek().is_some_and(char::is_ascii_digit) {
                    digits.push(chars.next().unwrap());
                }
                precision = digits.parse().unwrap_or(0);
            }
            other => conversion = other,
        }
    }
    let body = match conversion {
        'f' | 'F' | 'g' | 'G' => format!("{number:.precision$}"),
        'e' | 'E' => format!("{number:.precision$e}"),
        _ => return None,
    };
    let body = if conversion.is_ascii_uppercase() {
        body.to_uppercase()
    } else {
        body
    };
    let sign = if number.is_sign_negative() {
        "-"
    } else if plus {
        "+"
    } else if space {
        " "
    } else {
        ""
    };
    let body = body.strip_prefix('-').unwrap_or(&body);
    let length = sign.len() + body.len();
    if width > length {
        let padding = width - length;
        if left {
            Some(format!("{sign}{body}{}", " ".repeat(padding)))
        } else if zero {
            Some(format!("{sign}{}{body}", "0".repeat(padding)))
        } else {
            Some(format!("{}{sign}{body}", " ".repeat(padding)))
        }
    } else {
        Some(format!("{sign}{body}"))
    }
}

/// Truncates a rendered column title to `limit` display columns, adding an
/// ellipsis when enough room remains (the shell's `qrfTitleLimit()`).
fn limit_title_bytes(bytes: &[u8], limit: i32) -> Vec<u8> {
    if limit <= 0 {
        return bytes.to_vec();
    }
    let limit = limit as usize;
    if display_width(bytes) <= limit {
        return bytes.to_vec();
    }
    let keep = if limit >= 3 { limit - 3 } else { limit };
    let mut out = Vec::new();
    let mut used = 0usize;
    let mut index = 0usize;
    while index < bytes.len() {
        let byte = bytes[index];
        if byte < 0x80 {
            if byte == b'\t' || byte == b'\n' || byte == b'\r' {
                if used + 1 > keep {
                    break;
                }
                out.push(b' ');
                used += 1;
            } else if byte >= b' ' {
                if used + 1 > keep {
                    break;
                }
                out.push(byte);
                used += 1;
            }
            index += 1;
        } else {
            let (value, len) = decode_utf8(&bytes[index..]);
            let cells = crate::char_width(char::from_u32(value).unwrap_or('\u{fffd}'));
            if used + cells > keep {
                break;
            }
            out.extend_from_slice(&bytes[index..index + len]);
            used += cells;
            index += len;
        }
    }
    if limit >= 3 {
        out.extend_from_slice(b"...");
    }
    out
}

fn limit_chars(bytes: &[u8], limit: i32) -> Vec<u8> {
    let mut limit = limit;
    if limit < 4 {
        limit = 4;
    }
    let mut index = 0usize;
    let mut width = 0i32;
    while index < bytes.len() {
        let byte = bytes[index];
        if byte < b' ' {
            index += 1;
        } else if byte < 0x80 {
            width += 1;
            if width > limit {
                break;
            }
            index += 1;
        } else {
            let (value, len) = decode_utf8(&bytes[index..]);
            width += crate::char_width(char::from_u32(value).unwrap_or('\u{fffd}')) as i32;
            if width > limit {
                break;
            }
            index += len;
        }
    }
    if width > limit {
        let mut out = bytes[..index].to_vec();
        out.extend_from_slice(b"...");
        out
    } else {
        bytes.to_vec()
    }
}

/// Renders one query result using the current output mode.
pub fn print_result(
    result: &executor::QueryResult,
    state: &ModeState,
    titles_override: Option<Titles>,
) {
    let style = state.info().style;
    if style == Style::Count {
        let mut out = Vec::with_capacity(24);
        push_u64(&mut out, result.rows.len() as u64);
        out.push(b'\n');
        write_stdout(&out);
        return;
    }
    if style == Style::Off {
        return;
    }
    let titles = titles_override.unwrap_or(state.titles);
    let encoder = Encoder::new(state);
    match style {
        Style::Json => print_json(result, &encoder, state.char_limit),
        Style::JObject => print_jobject(result, &encoder, state.char_limit),
        Style::List => print_list_like(result, &encoder, state, titles),
        Style::Html => print_html(result, &encoder, state, titles),
        Style::Insert => print_insert(result, &encoder, state, titles),
        Style::Line => print_line(result, &encoder, state),
        Style::Box => print_grid(result, &encoder, state, titles, GridStyle::Box),
        Style::Table => print_grid(result, &encoder, state, titles, GridStyle::Table),
        Style::Markdown => print_grid(result, &encoder, state, titles, GridStyle::Markdown),
        Style::Column => print_grid(result, &encoder, state, titles, GridStyle::Column),
        Style::Count | Style::Off => {}
    }
}

fn header_visible(titles: Titles, rows: usize) -> bool {
    match titles {
        Titles::No => false,
        Titles::Yes => rows > 0,
        Titles::Always => true,
    }
}

fn append_list_row(
    out: &mut Vec<u8>,
    encoder: &Encoder<'_>,
    char_limit: i32,
    plain_text: bool,
    col_separator: &[u8],
    row_separator: &[u8],
    row: &[Value],
) {
    for (index, value) in row.iter().enumerate() {
        if index > 0 {
            out.extend_from_slice(col_separator);
        }
        if !plain_text {
            encoder.append_value(out, value, char_limit);
            continue;
        }
        match value {
            Value::Text(text) => append_plain_text(out, text.as_bytes(), encoder.escape),
            Value::Null => out.extend_from_slice(encoder.null.as_bytes()),
            Value::Integer(number) if encoder.ifmt.is_none() => push_i64(out, *number),
            _ => encoder.append_value(out, value, char_limit),
        }
    }
    out.extend_from_slice(row_separator);
}

fn print_list_like(
    result: &executor::QueryResult,
    encoder: &Encoder<'_>,
    state: &ModeState,
    titles: Titles,
) {
    if result.columns.is_empty() {
        return;
    }
    let col_separator = state.effective_col_separator().as_bytes();
    let row_separator = state.effective_row_separator().as_bytes();
    let estimated_row = result.columns.len().saturating_mul(16).max(16);
    let mut out = Vec::with_capacity(result.rows.len().saturating_mul(estimated_row));
    let title_encoding = state.effective_title(state.info().style);
    let show_header = header_visible(titles, result.rows.len());
    if show_header {
        for (index, column) in result.columns.iter().enumerate() {
            if index > 0 {
                out.extend_from_slice(col_separator);
            }
            encoder.encode_text_into(&mut out, column, title_encoding);
        }
        out.extend_from_slice(row_separator);
    }
    let plain_text = encoder.text == TextEncoding::Plain && state.char_limit <= 0;
    for row in &result.rows {
        append_list_row(
            &mut out,
            encoder,
            state.char_limit,
            plain_text,
            col_separator,
            row_separator,
            row,
        );
    }
    if state.row_count {
        let _ = writeln!(
            out,
            "({} row{})",
            result.rows.len(),
            if result.rows.len() == 1 { "" } else { "s" }
        );
    }
    write_stdout(&out);
}

/// Renders list-mode rows incrementally for a streaming statement.
///
/// Rendered bytes are written in bounded chunks. Callers invoke `finish` on
/// both success and error so the final partial chunk reaches stdout. Headers
/// and row counts are not rendered; callers only use this for headerless,
/// row-count-free list output.
pub struct ListRowRenderer<'a> {
    encoder: Encoder<'a>,
    col_separator: &'a [u8],
    row_separator: &'a [u8],
    char_limit: i32,
    plain_text: bool,
    has_columns: bool,
    single_column_plain: bool,
    out: Vec<u8>,
}

impl<'a> ListRowRenderer<'a> {
    /// Starts a list-mode renderer for `state`.
    #[must_use]
    pub fn new(state: &'a ModeState) -> Self {
        let encoder = Encoder::new(state);
        Self {
            col_separator: state.effective_col_separator().as_bytes(),
            row_separator: state.effective_row_separator().as_bytes(),
            char_limit: state.char_limit,
            plain_text: encoder.text == TextEncoding::Plain && state.char_limit <= 0,
            encoder,
            has_columns: false,
            single_column_plain: false,
            out: Vec::new(),
        }
    }

    /// Records the result's column names before any row is pushed.
    pub fn begin(&mut self, columns: &[String]) {
        self.has_columns = !columns.is_empty();
        self.single_column_plain = self.plain_text && columns.len() == 1;
    }

    /// Renders one row into the pending output buffer.
    #[inline]
    pub fn push_row(&mut self, row: &[Value]) {
        if !self.has_columns {
            return;
        }
        // Common case: one plain column, which needs no column separator and
        // no scratch formatting.
        if self.single_column_plain && let [value] = row {
            match value {
                Value::Text(text) => {
                    append_plain_text(&mut self.out, text.as_bytes(), self.encoder.escape);
                }
                Value::Null => {
                    self.out.extend_from_slice(self.encoder.null.as_bytes());
                }
                Value::Integer(number) if self.encoder.ifmt.is_none() => {
                    push_i64(&mut self.out, *number);
                }
                _ => self
                    .encoder
                    .append_value(&mut self.out, value, self.char_limit),
            }
            self.out.extend_from_slice(self.row_separator);
            self.write_full_chunk();
            return;
        }
        append_list_row(
            &mut self.out,
            &self.encoder,
            self.char_limit,
            self.plain_text,
            self.col_separator,
            self.row_separator,
            row,
        );
        self.write_full_chunk();
    }

    /// Renders a whole single-column batch into the pending output buffer.
    #[inline]
    pub fn push_column(&mut self, values: &[Value]) {
        if !self.has_columns {
            return;
        }
        // Common case: one plain column, with the per-row flags hoisted out
        // of the loop.
        if self.single_column_plain {
            let escape = self.encoder.escape;
            let null = self.encoder.null;
            let row_separator = self.row_separator;
            let char_limit = self.char_limit;
            let ifmt_none = self.encoder.ifmt.is_none();
            self.out.reserve(values.len());
            for value in values {
                match value {
                    Value::Text(text) => {
                        append_plain_text(&mut self.out, text.as_bytes(), escape);
                    }
                    Value::Null => {
                        self.out.extend_from_slice(null.as_bytes());
                    }
                    Value::Integer(number) if ifmt_none => {
                        push_i64(&mut self.out, *number);
                    }
                    _ => self
                        .encoder
                        .append_value(&mut self.out, value, char_limit),
                }
                self.out.extend_from_slice(row_separator);
                if self.out.len() >= crate::OUTPUT_BUFFER_SIZE {
                    write_stdout(&self.out);
                    self.out.clear();
                }
            }
            return;
        }
        for value in values {
            self.push_row(std::slice::from_ref(value));
        }
    }

    #[inline]
    fn write_full_chunk(&mut self) {
        if self.out.len() >= crate::OUTPUT_BUFFER_SIZE {
            write_stdout(&self.out);
            self.out.clear();
        }
    }

    /// Writes all rendered rows to the current output stream.
    pub fn finish(self) {
        write_stdout(&self.out);
    }
}

fn write_json_object(
    out: &mut Vec<u8>,
    result: &executor::QueryResult,
    row: &[Value],
    encoder: &Encoder<'_>,
    char_limit: i32,
) {
    out.push(b'{');
    for (index, value) in row.iter().enumerate() {
        if index > 0 {
            out.push(b',');
        }
        let name = result.columns.get(index).map_or("", String::as_str);
        encoder.encode_text_into(out, name, TextEncoding::Json);
        out.push(b':');
        encoder.append_value(out, value, char_limit);
    }
    out.push(b'}');
}

fn print_json(result: &executor::QueryResult, encoder: &Encoder<'_>, char_limit: i32) {
    if result.columns.is_empty() || result.rows.is_empty() {
        return;
    }
    let mut out = Vec::new();
    out.push(b'[');
    for (row_index, row) in result.rows.iter().enumerate() {
        if row_index > 0 {
            out.extend_from_slice(b",\n");
        }
        write_json_object(&mut out, result, row, encoder, char_limit);
    }
    out.extend_from_slice(b"]\n");
    write_stdout(&out);
}

fn print_jobject(result: &executor::QueryResult, encoder: &Encoder<'_>, char_limit: i32) {
    if result.columns.is_empty() || result.rows.is_empty() {
        return;
    }
    let mut out = Vec::new();
    for (row_index, row) in result.rows.iter().enumerate() {
        if row_index > 0 {
            out.push(b'\n');
        }
        write_json_object(&mut out, result, row, encoder, char_limit);
    }
    out.push(b'\n');
    write_stdout(&out);
}

fn print_html(
    result: &executor::QueryResult,
    encoder: &Encoder<'_>,
    state: &ModeState,
    titles: Titles,
) {
    if result.columns.is_empty() {
        return;
    }
    let mut out = Vec::new();
    if header_visible(titles, result.rows.len()) {
        out.extend_from_slice(b"<tr>");
        for column in &result.columns {
            out.extend_from_slice(b"\n<th>");
            encoder.encode_text_into(&mut out, column, TextEncoding::Html);
        }
        out.extend_from_slice(b"\n</tr>\n");
    }
    for row in &result.rows {
        out.extend_from_slice(b"<tr>");
        for value in row {
            out.extend_from_slice(b"\n<td>");
            encoder.append_value(&mut out, value, state.char_limit);
        }
        out.extend_from_slice(b"\n</tr>\n");
    }
    if state.row_count {
        let _ = writeln!(
            out,
            "<!-- {} row{} -->",
            result.rows.len(),
            if result.rows.len() == 1 { "" } else { "s" }
        );
    }
    write_stdout(&out);
}

fn print_insert(
    result: &executor::QueryResult,
    encoder: &Encoder<'_>,
    state: &ModeState,
    titles: Titles,
) {
    if result.columns.is_empty() {
        return;
    }
    let table = if state.table_name.is_empty() {
        "tab"
    } else {
        state.table_name.as_str()
    };
    let quoted_table = crate::quote_identifier(table);
    let mut out = Vec::new();
    let mut n_ins = 0usize;
    let mx_ins = state.multi_insert as usize;
    for row in &result.rows {
        let row_start = out.len();
        if n_ins == 0 || n_ins >= mx_ins {
            if n_ins != 0 {
                out.extend_from_slice(b";\n");
                n_ins = 0;
            }
            out.extend_from_slice(b"INSERT INTO ");
            out.extend_from_slice(quoted_table.as_bytes());
            if titles != Titles::No {
                out.push(b'(');
                for (index, column) in result.columns.iter().enumerate() {
                    if index > 0 {
                        out.push(b',');
                    }
                    out.extend_from_slice(crate::quote_identifier(column).as_bytes());
                }
                out.push(b')');
            }
            out.extend_from_slice(b" VALUES(");
        } else {
            out.extend_from_slice(b",\n  (");
        }
        for (index, value) in row.iter().enumerate() {
            if index > 0 {
                out.push(b',');
            }
            encoder.append_value(&mut out, value, state.char_limit);
        }
        n_ins += (out.len() - row_start) + 2;
        if n_ins >= mx_ins {
            out.extend_from_slice(b");\n");
            n_ins = 0;
        } else {
            out.push(b')');
        }
    }
    if state.row_count {
        if n_ins != 0 {
            out.extend_from_slice(b";\n");
            n_ins = 0;
        }
        let _ = writeln!(
            out,
            "/* {} row{} inserted */",
            result.rows.len(),
            if result.rows.len() == 1 { "" } else { "s" }
        );
    }
    if n_ins != 0 {
        out.extend_from_slice(b";\n");
    }
    write_stdout(&out);
}

/// Line mode: `name: value`, one column per line, blank line between records,
/// continuation lines indented past the label.
fn print_line(result: &executor::QueryResult, encoder: &Encoder<'_>, state: &ModeState) {
    if result.columns.is_empty() {
        return;
    }
    let names: Vec<String> = result
        .columns
        .iter()
        .map(|name| {
            if state.title_limit > 0 {
                String::from_utf8_lossy(&limit_title_bytes(name.as_bytes(), state.title_limit))
                    .into_owned()
            } else {
                name.clone()
            }
        })
        .collect();
    let mx = names
        .iter()
        .map(|name| crate::line_width(name))
        .max()
        .unwrap_or(0);
    let separator = state.effective_col_separator();
    let mut out = Vec::new();
    let mut rendered = Vec::new();
    for (row_index, row) in result.rows.iter().enumerate() {
        if row_index > 0 {
            out.push(b'\n');
        }
        for (index, value) in row.iter().enumerate() {
            let name = names.get(index).map_or("", String::as_str);
            let width = crate::line_width(name);
            spaces(&mut out, mx - width);
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(separator.as_bytes());
            rendered.clear();
            encoder.append_value(&mut rendered, value, state.char_limit);
            let rendered = if encoder.escape == Escape::Off && encoder.blob == BlobRender::Text {
                &rendered[..]
            } else {
                &rendered[..c_string_len(&rendered)]
            };
            let mut rest = rendered;
            let mut first = true;
            let mut count = 0i32;
            loop {
                let end = rest
                    .iter()
                    .position(|&byte| byte == b'\n')
                    .unwrap_or(rest.len());
                if !first {
                    spaces(&mut out, mx + separator.len());
                }
                first = false;
                count += 1;
                if state.line_limit > 0 && count > state.line_limit {
                    out.extend_from_slice(b"...");
                    out.push(b'\n');
                    break;
                }
                out.extend_from_slice(&rest[..end]);
                out.push(b'\n');
                if end == rest.len() {
                    break;
                }
                rest = &rest[end + 1..];
                if rest.is_empty() {
                    break;
                }
            }
        }
    }
    if state.row_count {
        if !result.rows.is_empty() {
            out.push(b'\n');
        }
        let _ = writeln!(
            out,
            "({} row{})",
            result.rows.len(),
            if result.rows.len() == 1 { "" } else { "s" }
        );
    }
    write_stdout(&out);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum GridStyle {
    Box,
    Table,
    Markdown,
    Column,
}

struct GridCell {
    lines: Vec<(Vec<u8>, usize)>,
    numeric: bool,
}

fn decode_utf8(bytes: &[u8]) -> (u32, usize) {
    let first = bytes[0];
    if first & 0xe0 == 0xc0 && bytes.get(1).is_some_and(|b| b & 0xc0 == 0x80) {
        let value = (u32::from(first & 0x1f) << 6) | u32::from(bytes[1] & 0x3f);
        return (value, 2);
    }
    if first & 0xf0 == 0xe0
        && bytes.get(1).is_some_and(|b| b & 0xc0 == 0x80)
        && bytes.get(2).is_some_and(|b| b & 0xc0 == 0x80)
    {
        let value = (u32::from(first & 0x0f) << 12)
            | (u32::from(bytes[1] & 0x3f) << 6)
            | u32::from(bytes[2] & 0x3f);
        return (value, 3);
    }
    if first & 0xf8 == 0xf0
        && bytes.get(1).is_some_and(|b| b & 0xc0 == 0x80)
        && bytes.get(2).is_some_and(|b| b & 0xc0 == 0x80)
        && bytes.get(3).is_some_and(|b| b & 0xc0 == 0x80)
    {
        let value = (u32::from(first & 0x07) << 18)
            | (u32::from(bytes[1] & 0x3f) << 12)
            | (u32::from(bytes[2] & 0x3f) << 6)
            | u32::from(bytes[3] & 0x3f);
        return (value, 4);
    }
    (0, 1)
}

fn expand_tabs_bytes(line: &[u8]) -> (Vec<u8>, usize) {
    let mut out = Vec::with_capacity(line.len());
    let mut width = 0usize;
    let mut index = 0;
    while index < line.len() {
        let byte = line[index];
        if byte == b'\t' {
            let next = (width + 8) & !7;
            spaces(&mut out, next - width);
            width = next;
            index += 1;
        } else if byte < 0x80 {
            out.push(byte);
            width += 1;
            index += 1;
        } else {
            let (value, len) = decode_utf8(&line[index..]);
            out.extend_from_slice(&line[index..index + len]);
            width += if len == 1 {
                1
            } else {
                crate::char_width(char::from_u32(value).unwrap_or('\u{fffd}'))
            };
            index += len;
        }
    }
    (out, width)
}

fn make_grid_cell(bytes: &[u8], numeric: bool) -> GridCell {
    let mut parts: Vec<&[u8]> = bytes.split(|&byte| byte == b'\n').collect();
    if bytes.last() == Some(&b'\n') {
        parts.pop();
    }
    if parts.is_empty() {
        parts.push(&[]);
    }
    let lines = parts
        .into_iter()
        .map(|line| {
            let line = if line.last() == Some(&b'\r') {
                &line[..line.len() - 1]
            } else {
                line
            };
            expand_tabs_bytes(line)
        })
        .collect();
    GridCell { lines, numeric }
}

fn char_at(line: &[u8], index: usize) -> (usize, usize) {
    let byte = line[index];
    if byte < 0x80 {
        (1, crate::char_width(char::from(byte)))
    } else {
        let (value, len) = decode_utf8(&line[index..]);
        let width = if len == 1 {
            1
        } else {
            crate::char_width(char::from_u32(value).unwrap_or('\u{fffd}'))
        };
        (len, width)
    }
}

fn is_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)
}

fn display_width(bytes: &[u8]) -> usize {
    let mut index = 0;
    let mut width = 0;
    while index < bytes.len() {
        let (len, cells) = char_at(bytes, index);
        width += cells;
        index += len;
    }
    width
}

fn qrf_alnum(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

/// Breaks one rendered line into segments no wider than `width` display
/// columns, preferring word boundaries when `word_wrap` is enabled.
#[allow(clippy::too_many_lines)]
fn wrap_line(line: &[u8], width: usize, word_wrap: bool) -> Vec<(Vec<u8>, usize)> {
    if width == 0 {
        return vec![(line.to_vec(), 0)];
    }
    let mut out = Vec::new();
    let mut start = 0usize;
    while start < line.len() {
        let mut rel = 0usize;
        let mut n = 0usize;
        let mut c: u8;
        loop {
            if start + rel >= line.len() {
                c = 0;
                break;
            }
            c = line[start + rel];
            if c >= 0x80 {
                let (len, cells) = char_at(line, start + rel);
                if n + cells > width {
                    break;
                }
                rel += len;
                n += cells;
            } else if c >= b' ' {
                if n == width {
                    break;
                }
                rel += 1;
                n += 1;
            } else if c == 0 || c == b'\n' {
                break;
            } else if c == b'\r' && line.get(start + rel + 1) == Some(&b'\n') {
                rel += 1;
                c = b'\n';
                break;
            } else if c == b'\t' {
                let cells = 8 - (n & 7);
                if n + cells > width {
                    break;
                }
                rel += 1;
                n += cells;
            } else if n == width {
                break;
            } else {
                rel += 1;
                n += 1;
            }
        }
        if c == 0 || c == b'\n' {
            let end = start + rel;
            out.push((line[start..end].to_vec(), n));
            start = end + usize::from(c == b'\n');
            if c == 0 {
                break;
            }
            continue;
        }
        let mut end_rel = rel;
        if word_wrap
            && start + end_rel < line.len()
            && !is_space(line[start + end_rel])
            && qrf_alnum(c) == qrf_alnum(line[start + end_rel])
        {
            let half = rel / 2;
            let mut k = rel as i32 - 1;
            while k >= half as i32 {
                if is_space(line[start + k as usize]) {
                    break;
                }
                k -= 1;
            }
            if k < half as i32 && half > 0 {
                k = rel as i32;
                while k >= half as i32 {
                    let left = line[start + (k as usize) - 1];
                    let right = line.get(start + k as usize).copied().unwrap_or(0);
                    if qrf_alnum(left) != qrf_alnum(right) && (right & 0xc0) != 0x80 {
                        break;
                    }
                    k -= 1;
                }
            }
            if k >= half as i32 {
                end_rel = k as usize;
            }
        }
        if end_rel == 0 {
            end_rel = 1;
        }
        let end = (start + end_rel).min(line.len());
        let segment = &line[start..end];
        out.push((segment.to_vec(), display_width(segment)));
        let mut next = end;
        while next < line.len() && matches!(line[next], b' ' | b'\t' | b'\r') {
            next += 1;
        }
        start = next.max(start + 1);
    }
    if out.is_empty() {
        out.push((Vec::new(), 0));
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn box_separator(
    out: &mut Vec<u8>,
    widths: &[usize],
    left: &str,
    middle: &str,
    right: &str,
    double: bool,
    border: bool,
    margin: usize,
) {
    if border {
        out.extend_from_slice(left.as_bytes());
    }
    for (index, width) in widths.iter().enumerate() {
        if index > 0 {
            out.extend_from_slice(middle.as_bytes());
        }
        let dash = if double { "═" } else { "─" };
        for _ in 0..(width + margin) {
            out.extend_from_slice(dash.as_bytes());
        }
    }
    if border {
        out.extend_from_slice(right.as_bytes());
    }
    out.push(b'\n');
}

fn ascii_separator(out: &mut Vec<u8>, widths: &[usize], junction: u8, border: bool, margin: usize) {
    if border {
        out.push(junction);
    }
    for (index, width) in widths.iter().enumerate() {
        if index > 0 {
            out.push(junction);
        }
        out.resize(out.len() + width + margin, b'-');
    }
    if border {
        out.push(junction);
    }
    out.push(b'\n');
}

fn column_separator(out: &mut Vec<u8>, widths: &[usize], margin: usize) {
    let gap = match margin {
        0 | 1 => 1,
        m => m.min(5),
    };
    for (index, width) in widths.iter().enumerate() {
        out.resize(out.len() + width, b'-');
        if index + 1 < widths.len() {
            out.resize(out.len() + gap, b' ');
        } else {
            while out.last() == Some(&b' ') {
                out.pop();
            }
            out.push(b'\n');
        }
    }
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn render_grid_row(
    out: &mut Vec<u8>,
    row: &[GridCell],
    widths: &[usize],
    align: &[Align],
    title: bool,
    style: GridStyle,
    border: bool,
    margin: usize,
    line_limit: i32,
) {
    let row_start: &[u8] = match style {
        GridStyle::Box => {
            if margin != 0 {
                if border {
                    "│ ".as_bytes()
                } else {
                    " ".as_bytes()
                }
            } else if border {
                "│".as_bytes()
            } else {
                b""
            }
        }
        GridStyle::Table | GridStyle::Markdown => {
            if margin != 0 {
                if border || style == GridStyle::Markdown {
                    "| ".as_bytes()
                } else {
                    " ".as_bytes()
                }
            } else if border || style == GridStyle::Markdown {
                "|".as_bytes()
            } else {
                b""
            }
        }
        GridStyle::Column => b"",
    };
    let col_sep: &[u8] = match style {
        GridStyle::Box => {
            if margin != 0 {
                " │ ".as_bytes()
            } else {
                "│".as_bytes()
            }
        }
        GridStyle::Table | GridStyle::Markdown => {
            if margin != 0 {
                " | ".as_bytes()
            } else {
                "|".as_bytes()
            }
        }
        GridStyle::Column => b"",
    };
    let trim = style == GridStyle::Column
        || (!border && matches!(style, GridStyle::Box | GridStyle::Table));

    let height = row.iter().map(|cell| cell.lines.len()).max().unwrap_or(1);
    let shown = if line_limit > 0 {
        height.min(line_limit as usize)
    } else {
        height
    };
    let height = shown;
    for line_index in 0..height {
        out.extend_from_slice(row_start);
        for column in 0..widths.len() {
            let (bytes, width) = row
                .get(column)
                .and_then(|cell| cell.lines.get(line_index))
                .map_or((&[][..], 0), |(bytes, width)| (bytes.as_slice(), *width));
            let padding = widths[column].saturating_sub(width);
            if title {
                let left = padding / 2;
                spaces(out, left);
                out.extend_from_slice(bytes);
                spaces(out, padding - left);
            } else {
                let alignment = match align.get(column).copied().unwrap_or(Align::Auto) {
                    Align::Auto => {
                        if row.get(column).is_some_and(|cell| cell.numeric) {
                            Align::Right
                        } else {
                            Align::Left
                        }
                    }
                    other => other,
                };
                match alignment {
                    Align::Right => {
                        spaces(out, padding);
                        out.extend_from_slice(bytes);
                    }
                    Align::Center => {
                        let left = padding / 2;
                        spaces(out, left);
                        out.extend_from_slice(bytes);
                        spaces(out, padding - left);
                    }
                    Align::Auto | Align::Left => {
                        out.extend_from_slice(bytes);
                        spaces(out, padding);
                    }
                }
            }
            if column + 1 < widths.len() {
                if style == GridStyle::Column {
                    out.resize(
                        out.len()
                            + match margin {
                                0 | 1 => 1,
                                m => m.min(5),
                            },
                        b' ',
                    );
                } else {
                    out.extend_from_slice(col_sep);
                }
            } else {
                if trim {
                    while out.last() == Some(&b' ') {
                        out.pop();
                    }
                }
                match style {
                    GridStyle::Box => {
                        if border && margin != 0 {
                            out.extend_from_slice(" │\n".as_bytes());
                        } else if border {
                            out.extend_from_slice("│\n".as_bytes());
                        } else {
                            out.push(b'\n');
                        }
                    }
                    GridStyle::Table => {
                        if border {
                            if margin != 0 {
                                out.extend_from_slice(" |\n".as_bytes());
                            } else {
                                out.extend_from_slice("|\n".as_bytes());
                            }
                        } else {
                            out.push(b'\n');
                        }
                    }
                    GridStyle::Markdown => {
                        if margin != 0 {
                            out.extend_from_slice(" |\n".as_bytes());
                        } else {
                            out.extend_from_slice("|\n".as_bytes());
                        }
                    }
                    GridStyle::Column => out.push(b'\n'),
                }
            }
        }
    }
    if line_limit > 0 && row.iter().any(|cell| cell.lines.len() > height) {
        out.extend_from_slice(row_start);
        for column in 0..widths.len() {
            let has_more = row
                .get(column)
                .is_some_and(|cell| cell.lines.len() > height);
            if has_more {
                let dots = b"...";
                let count = dots.len().min(widths[column]);
                let padding = widths[column].saturating_sub(count);
                let alignment = match align.get(column).copied().unwrap_or(Align::Auto) {
                    Align::Auto => {
                        if row.get(column).is_some_and(|cell| cell.numeric) {
                            Align::Right
                        } else {
                            Align::Left
                        }
                    }
                    other => other,
                };
                match alignment {
                    Align::Right => {
                        spaces(out, padding);
                        out.extend_from_slice(&dots[..count]);
                    }
                    Align::Center => {
                        let left = padding / 2;
                        spaces(out, left);
                        out.extend_from_slice(&dots[..count]);
                        spaces(out, padding - left);
                    }
                    Align::Auto | Align::Left => {
                        out.extend_from_slice(&dots[..count]);
                        spaces(out, padding);
                    }
                }
            } else {
                spaces(out, widths[column]);
            }
            if column + 1 < widths.len() {
                if style == GridStyle::Column {
                    out.resize(
                        out.len()
                            + match margin {
                                0 | 1 => 1,
                                m => m.min(5),
                            },
                        b' ',
                    );
                } else {
                    out.extend_from_slice(col_sep);
                }
            } else {
                if trim {
                    while out.last() == Some(&b' ') {
                        out.pop();
                    }
                }
                match style {
                    GridStyle::Box => {
                        if border && margin != 0 {
                            out.extend_from_slice(" │\n".as_bytes());
                        } else if border {
                            out.extend_from_slice("│\n".as_bytes());
                        } else {
                            out.push(b'\n');
                        }
                    }
                    GridStyle::Table => {
                        if border {
                            if margin != 0 {
                                out.extend_from_slice(" |\n".as_bytes());
                            } else {
                                out.extend_from_slice("|\n".as_bytes());
                            }
                        } else {
                            out.push(b'\n');
                        }
                    }
                    GridStyle::Markdown => {
                        if margin != 0 {
                            out.extend_from_slice(" |\n".as_bytes());
                        } else {
                            out.extend_from_slice("|\n".as_bytes());
                        }
                    }
                    GridStyle::Column => out.push(b'\n'),
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn restrict_widths(
    widths: &mut [usize],
    natural: &[usize],
    align: &[Align],
    style: GridStyle,
    border: bool,
    screen: i32,
) -> usize {
    let columns = widths.len();
    let sep_width = |margin: bool| -> usize {
        if style == GridStyle::Column {
            if margin {
                columns * 2 - 2
            } else {
                columns.saturating_sub(1)
            }
        } else {
            let mut width = if margin { columns * 3 + 1 } else { columns + 1 };
            if !border {
                width = width.saturating_sub(2);
            }
            width
        }
    };
    let sum: usize = widths.iter().sum();
    if (screen as usize) >= sum + sep_width(true) {
        return 2;
    }
    let target = i64::from(screen) - (sep_width(false) as i64);
    let mut sum = sum as i64;
    while sum > target {
        let mut pick: Option<usize> = None;
        let mut max = 0usize;
        for index in 0..columns {
            let width = widths[index];
            if width > max
                && width > 8
                && (width > 16 || width * 2 > natural[index])
                && (align[index] == Align::Auto || align[index] == Align::Left)
            {
                pick = Some(index);
                max = width;
            }
        }
        let Some(index) = pick else {
            break;
        };
        let gain = if max >= 16 { max / 2 } else { max - 8 };
        let gain = gain.min((sum - target) as usize);
        if gain == 0 {
            break;
        }
        sum -= gain as i64;
        widths[index] -= gain;
    }
    0
}

/// Converts a single-column, headerless `split` table into multiple
/// side-by-side columns that fit the screen width.
fn split_column(
    rows: &[Vec<GridCell>],
    natural_width: usize,
    screen: i32,
) -> Option<(Vec<Vec<GridCell>>, Vec<usize>, usize)> {
    let count = rows.len();
    let cell_widths: Vec<usize> = rows
        .iter()
        .map(|row| {
            row.first().map_or(0, |cell| {
                cell.lines
                    .iter()
                    .map(|(_, width)| *width)
                    .max()
                    .unwrap_or(0)
            })
        })
        .collect();
    let mut best_cols = 1usize;
    let mut best_widths: Vec<usize> = vec![natural_width];
    let mut cols = 2usize;
    while cols <= count {
        let nr = count.div_ceil(cols);
        let mut widths = vec![0usize; cols];
        for (index, width) in cell_widths.iter().enumerate() {
            let col = index / nr;
            if col < cols {
                widths[col] = widths[col].max(*width);
            }
        }
        let total: usize = widths.iter().sum::<usize>() + 2 * (cols - 1);
        if total > screen as usize {
            break;
        }
        best_cols = cols;
        best_widths = widths;
        if nr == 1 {
            break;
        }
        cols += 1;
        while count.div_ceil(cols) == nr {
            cols += 1;
        }
    }
    if best_cols == 1 {
        return None;
    }
    let nr = count.div_ceil(best_cols);
    let mut new_rows: Vec<Vec<GridCell>> = (0..nr)
        .map(|_| {
            (0..best_cols)
                .map(|_| GridCell {
                    lines: vec![(Vec::new(), 0)],
                    numeric: false,
                })
                .collect()
        })
        .collect();
    for (index, row) in rows.iter().enumerate() {
        let target_row = index % nr;
        let target_col = index / nr;
        if target_row < nr && target_col < best_cols {
            new_rows[target_row][target_col] = GridCell {
                lines: row[0].lines.clone(),
                numeric: row[0].numeric,
            };
        }
    }
    let sum: usize = best_widths.iter().sum();
    let gap = ((screen as usize).saturating_sub(sum)) / (best_cols - 1);
    Some((new_rows, best_widths, gap.min(5)))
}

fn leaked_blob<'a>(encoder: &Encoder<'_>, value: &'a Value) -> Option<&'a [u8]> {
    if encoder.escape == Escape::Off && encoder.blob == BlobRender::Text {
        match value {
            Value::Blob(bytes) => Some(bytes),
            _ => None,
        }
    } else {
        None
    }
}

#[allow(clippy::too_many_lines)]
fn print_grid(
    result: &executor::QueryResult,
    encoder: &Encoder<'_>,
    state: &ModeState,
    titles: Titles,
    style: GridStyle,
) {
    if result.columns.is_empty() {
        return;
    }
    let data_rows = result.rows.len();
    if data_rows == 0 && titles != Titles::Always {
        if state.row_count {
            write_stdout(b"(0 rows)\n");
        }
        return;
    }
    let title_encoding = state.effective_title(state.info().style);
    let mut rows: Vec<Vec<GridCell>> = Vec::new();
    let mut scratch = Vec::new();
    if titles != Titles::No {
        rows.push(
            result
                .columns
                .iter()
                .map(|column| {
                    scratch.clear();
                    encoder.encode_text_into(&mut scratch, column, title_encoding);
                    make_grid_cell(
                        &limit_title_bytes(&scratch, state.title_limit),
                        false,
                    )
                })
                .collect(),
        );
    }
    let mut leaked = Vec::new();
    for row in &result.rows {
        rows.push(
            row.iter()
                .map(|value| {
                    if let Some(bytes) = leaked_blob(encoder, value) {
                        leaked.extend_from_slice(bytes);
                        make_grid_cell(&[], matches!(value, Value::Integer(_) | Value::Real(_)))
                    } else {
                        scratch.clear();
                        encoder.append_value(&mut scratch, value, state.char_limit);
                        make_grid_cell(
                            &scratch,
                            matches!(value, Value::Integer(_) | Value::Real(_)),
                        )
                    }
                })
                .collect(),
        );
    }
    if !leaked.is_empty() {
        write_stdout(&leaked);
    }

    let columns = result.columns.len();
    let mut widths = vec![0usize; columns];
    for row in &rows {
        for (index, cell) in row.iter().enumerate().take(columns) {
            for (_, width) in &cell.lines {
                widths[index] = widths[index].max(*width);
            }
        }
    }
    let natural = widths.clone();
    let mut align = vec![Align::Auto; columns];
    for (index, alignment) in state.align.iter().enumerate().take(columns) {
        align[index] = *alignment;
    }
    let mut fixed = vec![false; columns];
    for (index, width) in state.widths.iter().enumerate().take(columns) {
        if *width != 0 {
            widths[index] = width.unsigned_abs() as usize;
            fixed[index] = true;
            if *width < 0 && align[index] == Align::Auto {
                align[index] = Align::Right;
            }
        }
    }
    if state.wrap > 0 {
        let wrap = state.wrap as usize;
        for index in 0..columns {
            if !fixed[index] && widths[index] > wrap {
                widths[index] = wrap;
            }
        }
    }
    for (index, width) in widths.iter_mut().enumerate() {
        if *width == 1 && column_has_wide(&rows, index) {
            *width = 2;
        }
    }

    let border = state.border != Border::Off;
    let screen = state.screen_width();
    let mut margin = 2usize;
    let mut split_done = false;
    if style == GridStyle::Column
        && titles == Titles::No
        && columns == 1
        && rows.len() > 1
        && state.split_column
        && screen > 0
        && (screen as usize) > widths[0] + 3
        && let Some((new_rows, new_widths, new_margin)) = split_column(&rows, widths[0], screen)
    {
        rows = new_rows;
        widths = new_widths;
        align = vec![Align::Auto; widths.len()];
        margin = new_margin;
        split_done = true;
    }
    if !split_done && screen > 0 {
        margin = restrict_widths(&mut widths, &natural, &align, style, border, screen);
    }

    let word_wrap = state.word_wrap_enabled();
    for row in &mut rows {
        for (index, cell) in row.iter_mut().enumerate() {
            let width = widths.get(index).copied().unwrap_or(0);
            if width > 0 {
                let mut lines = Vec::new();
                for (bytes, _) in &cell.lines {
                    lines.extend(wrap_line(bytes, width, word_wrap));
                }
                cell.lines = lines;
            }
        }
    }

    let multiline = rows.iter().flatten().any(|cell| cell.lines.len() > 1);
    let mut out = Vec::new();
    match style {
        GridStyle::Box => {
            if border {
                box_separator(&mut out, &widths, "╭", "┬", "╮", false, border, margin);
            }
        }
        GridStyle::Table => {
            if border {
                ascii_separator(&mut out, &widths, b'+', border, margin);
            }
        }
        GridStyle::Markdown | GridStyle::Column => {}
    }

    for (index, row) in rows.iter().enumerate() {
        render_grid_row(
            &mut out,
            row,
            &widths,
            &align,
            titles != Titles::No && index == 0,
            style,
            border,
            margin,
            state.line_limit,
        );
        if index + 1 >= rows.len() {
            continue;
        }
        if index == 0 && titles != Titles::No {
            match style {
                GridStyle::Box => {
                    box_separator(&mut out, &widths, "╞", "╪", "╡", true, border, margin);
                }
                GridStyle::Table => ascii_separator(&mut out, &widths, b'+', border, margin),
                GridStyle::Markdown => ascii_separator(&mut out, &widths, b'|', border, margin),
                GridStyle::Column => column_separator(&mut out, &widths, margin),
            }
        } else if multiline {
            match style {
                GridStyle::Box => {
                    box_separator(&mut out, &widths, "├", "┼", "┤", false, border, margin);
                }
                GridStyle::Table => ascii_separator(&mut out, &widths, b'+', border, margin),
                GridStyle::Markdown => {}
                GridStyle::Column => {
                    while out.last() == Some(&b' ') {
                        out.pop();
                    }
                    out.push(b'\n');
                }
            }
        }
    }

    match style {
        GridStyle::Box => {
            if data_rows > 0 {
                if border {
                    box_separator(&mut out, &widths, "╰", "┴", "╯", false, border, margin);
                }
            } else {
                box_separator(&mut out, &widths, "╘", "╧", "╛", true, border, margin);
            }
        }
        GridStyle::Table => {
            if border || data_rows == 0 {
                ascii_separator(&mut out, &widths, b'+', border, margin);
            }
        }
        GridStyle::Markdown => {
            if data_rows == 0 {
                ascii_separator(&mut out, &widths, b'|', border, margin);
            }
        }
        GridStyle::Column => {
            if data_rows == 0 {
                column_separator(&mut out, &widths, margin);
            }
        }
    }
    if state.row_count {
        let _ = writeln!(
            out,
            "({} row{})",
            data_rows,
            if data_rows == 1 { "" } else { "s" }
        );
    }
    write_stdout(&out);
}

fn column_has_wide(rows: &[Vec<GridCell>], column: usize) -> bool {
    for row in rows {
        if let Some(cell) = row.get(column) {
            for (bytes, _) in &cell.lines {
                let mut index = 0usize;
                while index < bytes.len() {
                    if bytes[index] >= 0x80 {
                        let (value, len) = decode_utf8(&bytes[index..]);
                        if crate::char_width(char::from_u32(value).unwrap_or('\u{fffd}')) > 1 {
                            return true;
                        }
                        index += len;
                    } else {
                        index += 1;
                    }
                }
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_row_renderer_matches_list_layout() {
        let state = ModeState::default();
        let columns = vec!["a".to_owned(), "b".to_owned()];
        let mut renderer = ListRowRenderer::new(&state);
        renderer.begin(&columns);
        renderer.push_row(&[Value::Text("x".into()), Value::Null]);
        renderer.push_row(&[Value::Integer(1), Value::Text("y|z".into())]);
        assert_eq!(renderer.out, b"x|\n1|y|z\n");

        let mut renderer = ListRowRenderer::new(&state);
        renderer.begin(&[]);
        renderer.push_row(&[Value::Integer(1)]);
        assert_eq!(renderer.out, [] as [u8; 0]);
    }

    #[test]
    fn list_row_renderer_uses_state_null_and_separators() {
        let state = ModeState {
            nullvalue: "NULL".to_owned(),
            col_separator: ",".to_owned(),
            row_separator: ";".to_owned(),
            ..Default::default()
        };
        let columns = vec!["a".to_owned(), "b".to_owned()];
        let mut renderer = ListRowRenderer::new(&state);
        renderer.begin(&columns);
        renderer.push_row(&[Value::Null, Value::Text("v".into())]);
        assert_eq!(renderer.out, b"NULL,v;");

        let state = ModeState {
            row_separator: ";".to_owned(),
            ..Default::default()
        };
        let columns = vec!["a".to_owned()];
        let mut renderer = ListRowRenderer::new(&state);
        renderer.begin(&columns);
        renderer.push_row(&[Value::Text("text".into())]);
        assert_eq!(renderer.out, b"text;");
    }

    #[test]
    fn list_row_renderer_writes_large_results_in_chunks() {
        let state = ModeState::default();
        let columns = vec!["a".to_owned()];
        let value = Value::Text("x".repeat(1024));
        let expected = [vec![b'x'; 1024], vec![b'\n']].concat().repeat(80);
        for columnar in [false, true] {
            crate::capture_start();
            let mut renderer = ListRowRenderer::new(&state);
            renderer.begin(&columns);
            if columnar {
                let values = vec![value.clone(); 80];
                renderer.push_column(&values);
            } else {
                for _ in 0..80 {
                    renderer.push_row(std::slice::from_ref(&value));
                }
            }
            assert!(renderer.out.len() < crate::OUTPUT_BUFFER_SIZE);
            renderer.finish();
            assert_eq!(crate::capture_take(), expected);
        }
    }
}
