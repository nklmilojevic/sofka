use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::theme;

// Display width of a non-control grapheme in terminal cells, matching
// ratatui-core's adjustment for halfwidth katakana sound marks.
fn grapheme_cell_width(grapheme: &str) -> usize {
    if grapheme.len() == 1 {
        1
    } else {
        grapheme.width()
            + grapheme
                .chars()
                .filter(|c| matches!(*c, '\u{FF9E}' | '\u{FF9F}'))
                .count()
    }
}

pub(super) fn render_line_slice(
    line: &Line<'_>,
    virtual_indent: usize,
    line_skip: usize,
    source_start: usize,
    source_end: usize,
    dst: Rect,
    buf: &mut ratatui::buffer::Buffer,
) {
    let mut line_col = 0usize;
    for (span_idx, span) in line.spans.iter().enumerate() {
        let has_next_span = span_idx + 1 < line.spans.len();
        let span_start_col = line_col;
        let mut render_col = span_start_col;
        let mut span_started = false;
        let mut span_start_vx = 0usize;
        let mut finished_span = true;

        for grapheme in span.content.graphemes(true) {
            if render_col < line_skip {
                render_col += grapheme.width();
                continue;
            }
            if grapheme.contains(char::is_control) {
                continue;
            }
            let width = grapheme_cell_width(grapheme);
            let vx = virtual_indent + (render_col - line_skip);
            let is_first = !span_started;
            if is_first {
                span_started = true;
                span_start_vx = vx;
            }
            if width == 0 {
                if vx > source_end {
                    finished_span = false;
                    break;
                }
                if is_first {
                    if vx >= source_start && vx < source_end {
                        buf[(dst.x + (vx - source_start) as u16, dst.y)]
                            .set_symbol(grapheme)
                            .set_style(span.style);
                    }
                } else if vx == span_start_vx {
                    if vx >= source_start && vx < source_end {
                        append_cell_symbol(
                            &mut buf[(dst.x + (vx - source_start) as u16, dst.y)],
                            grapheme,
                        )
                        .set_style(span.style);
                    }
                } else if vx > source_start && vx <= source_end {
                    append_cell_symbol(
                        &mut buf[(dst.x + (vx - 1 - source_start) as u16, dst.y)],
                        grapheme,
                    )
                    .set_style(span.style);
                }
                continue;
            }
            if vx >= source_end || vx.saturating_add(width) > source_end {
                finished_span = false;
                break;
            }
            if vx >= source_start {
                let x = dst.x + (vx - source_start) as u16;
                if !is_first && vx == span_start_vx {
                    append_cell_symbol(&mut buf[(x, dst.y)], grapheme).set_style(span.style);
                } else {
                    buf[(x, dst.y)].set_symbol(grapheme).set_style(span.style);
                }
                for dx in 1..width {
                    let cell = &mut buf[(x + dx as u16, dst.y)];
                    let bg = span.style.bg.unwrap_or(cell.bg);
                    cell.reset();
                    cell.set_bg(bg);
                }
            }
            render_col += width;
        }

        if !finished_span {
            return;
        }
        if has_next_span {
            // Match ratatui's Line::render advancing past each span by `span.width()`.
            line_col = span_start_col + span.width();
        }
    }
}

fn append_cell_symbol<'a>(
    cell: &'a mut ratatui::buffer::Cell,
    symbol: &str,
) -> &'a mut ratatui::buffer::Cell {
    let mut combined = String::with_capacity(cell.symbol().len() + symbol.len());
    combined.push_str(cell.symbol());
    combined.push_str(symbol);
    cell.set_symbol(&combined)
}

// Display width of a single extended grapheme cluster in terminal columns.
// Control-only graphemes (such as `\t`) take 0 columns, matching ratatui's
// `Span::render` skipping control graphemes.
pub(super) fn grapheme_width(g: &str) -> usize {
    if g.chars().all(char::is_control) {
        0
    } else {
        UnicodeWidthStr::width(g)
    }
}

pub(super) fn should_wrap_before(col: usize, w: usize, width: usize) -> bool {
    w > 0 && col + w > width && col > 0
}

fn wrapped_height_plain(s: &str, width: usize) -> usize {
    if s.is_ascii() {
        let cols = if s.bytes().any(|b| b.is_ascii_control()) {
            s.bytes().filter(|b| !b.is_ascii_control()).count()
        } else {
            s.len()
        };
        return cols.div_ceil(width).max(1);
    }
    let mut rows = 1usize;
    let mut col = 0usize;
    for g in s.graphemes(true) {
        let w = grapheme_width(g);
        if should_wrap_before(col, w, width) {
            rows += 1;
            col = 0;
        }
        col += w;
    }
    rows
}

pub(crate) fn wrapped_height(raw: &str, width: usize) -> usize {
    let width = width.max(1);
    if memchr::memchr(0x1b, raw.as_bytes()).is_none() {
        return wrapped_height_plain(raw, width);
    }
    if raw.is_ascii() {
        let mut cols = 0usize;
        for part in AnsiIter::new(raw) {
            if let AnsiPart::Text(chunk) = part {
                cols += chunk.bytes().filter(|b| !b.is_ascii_control()).count();
            }
        }
        return cols.div_ceil(width).max(1);
    }
    let stripped = strip_ansi(raw);
    wrapped_height_plain(&stripped, width)
}

pub(super) fn skip_columns(line: Line<'_>, skip: usize) -> Line<'static> {
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut col = 0usize;
    for span in line.spans {
        let mut kept = String::new();
        for g in span.content.graphemes(true) {
            let w = UnicodeWidthStr::width(g);
            if col >= skip {
                kept.push_str(g);
            } else if col + w > skip {
                kept.push_str(&" ".repeat(col + w - skip));
            }
            col += w;
        }
        if !kept.is_empty() {
            spans.push(Span::styled(kept, span.style));
        }
    }
    Line {
        style: line.style,
        alignment: line.alignment,
        ..Line::from(spans)
    }
}

pub(super) fn wrap_line<'a>(line: Line<'a>, width: usize) -> Vec<Line<'a>> {
    let line_style = line.style;
    let alignment = line.alignment;
    let width = width.max(1);
    let mut out: Vec<Line> = Vec::new();
    let mut cur: Vec<Span> = Vec::new();
    let mut col = 0usize;
    for span in line.spans {
        let style = span.style;
        let mut buf = String::new();
        for g in span.content.graphemes(true) {
            let w = grapheme_width(g);
            if should_wrap_before(col, w, width) {
                if !buf.is_empty() {
                    cur.push(Span::styled(std::mem::take(&mut buf), style));
                }
                out.push(Line {
                    style: line_style,
                    alignment,
                    ..Line::from(std::mem::take(&mut cur))
                });
                col = 0;
            }
            buf.push_str(g);
            col += w;
        }
        if !buf.is_empty() {
            cur.push(Span::styled(buf, style));
        }
    }
    out.push(Line {
        style: line_style,
        alignment,
        ..Line::from(cur)
    });
    out
}

fn highlight_style() -> Style {
    Style::default()
        .bg(theme::yellow())
        .fg(theme::crust())
        .add_modifier(Modifier::BOLD)
}

pub(super) fn push_highlighted(
    spans: &mut Vec<Span<'static>>,
    text: &str,
    needle: &str,
    base: Style,
) {
    if needle.is_empty() {
        if !text.is_empty() {
            spans.push(Span::styled(text.to_string(), base));
        }
        return;
    }
    let hl = highlight_style();
    let mut idx = 0;
    for std::ops::Range { start, end } in match_ranges(text, needle) {
        if start > idx {
            spans.push(Span::styled(text[idx..start].to_string(), base));
        }
        spans.push(Span::styled(text[start..end].to_string(), hl));
        idx = end;
    }
    if idx < text.len() {
        spans.push(Span::styled(text[idx..].to_string(), base));
    }
}

pub(super) fn match_ranges(text: &str, needle: &str) -> Vec<std::ops::Range<usize>> {
    let pat: String = needle.chars().flat_map(char::to_lowercase).collect();
    if pat.is_empty() {
        return Vec::new();
    }
    let mut hay = String::with_capacity(text.len());
    let mut starts = Vec::with_capacity(text.len() + 1);
    for (at, c) in text.char_indices() {
        starts.push((hay.len(), at));
        hay.extend(c.to_lowercase());
    }
    starts.push((hay.len(), text.len()));
    let original = |at: usize| {
        starts
            .binary_search_by_key(&at, |&(hay, _)| hay)
            .ok()
            .map(|i| starts[i].1)
    };
    let mut matches = Vec::new();
    let mut from = 0;
    while let Some(pos) = hay[from..].find(&pat) {
        let start = from + pos;
        let end = start + pat.len();
        if let (Some(text_start), Some(text_end)) = (original(start), original(end)) {
            matches.push(text_start..text_end);
            from = end;
        } else {
            from = start + hay[start..].chars().next().map_or(1, char::len_utf8);
        }
    }
    matches
}

pub(super) struct AnsiRun {
    pub(super) text: String,
    pub(super) color: Option<Color>,
    pub(super) bold: bool,
}

enum AnsiPart<'a> {
    Text(&'a str),
    Sgr(&'a str),
}

struct AnsiIter<'a> {
    s: &'a str,
    pos: usize,
}

impl<'a> AnsiIter<'a> {
    fn new(s: &'a str) -> Self {
        Self { s, pos: 0 }
    }
}

impl<'a> Iterator for AnsiIter<'a> {
    type Item = AnsiPart<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        let bytes = self.s.as_bytes();
        while self.pos < bytes.len() {
            if bytes[self.pos] != 0x1b {
                let start = self.pos;
                let end = match memchr::memchr(0x1b, &bytes[start..]) {
                    Some(offset) => start + offset,
                    None => bytes.len(),
                };
                self.pos = end;
                return Some(AnsiPart::Text(&self.s[start..end]));
            }

            let esc = self.pos;
            let Some(&intro) = bytes.get(esc + 1) else {
                self.pos = bytes.len();
                return None;
            };

            match intro {
                b'[' => {
                    let param_start = esc + 2;
                    let mut j = param_start;
                    while bytes.get(j).is_some_and(|&b| (0x30..=0x3f).contains(&b)) {
                        j += 1;
                    }
                    let param_end = j;
                    let inter_start = j;
                    while bytes.get(j).is_some_and(|&b| (0x20..=0x2f).contains(&b)) {
                        j += 1;
                    }
                    let inter_end = j;
                    match bytes.get(j).copied() {
                        Some(final_byte) if (0x40..=0x7e).contains(&final_byte) => {
                            self.pos = j + 1;
                            let params = &self.s[param_start..param_end];
                            let is_standard_sgr = final_byte == b'm'
                                && inter_start == inter_end
                                && !params.bytes().any(|b| b >= 0x3c);
                            if is_standard_sgr {
                                return Some(AnsiPart::Sgr(params));
                            }
                        }
                        Some(CAN | SUB) => {
                            self.pos = j + 1;
                        }
                        None => {
                            self.pos = bytes.len();
                        }
                        Some(_) => {
                            self.pos = j;
                        }
                    }
                }
                b']' => {
                    self.pos = scan_control_string(bytes, esc + 2, true);
                }
                b'P' | b'X' | b'^' | b'_' => {
                    self.pos = scan_control_string(bytes, esc + 2, false);
                }
                _ => {
                    let mut j = esc + 1;
                    while bytes.get(j).is_some_and(|&b| (0x20..=0x2f).contains(&b)) {
                        j += 1;
                    }
                    match bytes.get(j).copied() {
                        Some(b) if (0x30..=0x7e).contains(&b) => {
                            self.pos = j + 1;
                        }
                        Some(CAN | SUB) => {
                            self.pos = j + 1;
                        }
                        None => {
                            self.pos = bytes.len();
                        }
                        Some(_) => {
                            self.pos = j.max(esc + 1);
                        }
                    }
                }
            }
        }
        None
    }
}

const BEL: u8 = 0x07;
const CAN: u8 = 0x18;
const SUB: u8 = 0x1a;
const ST_UTF8_LEAD: u8 = 0xc2;
const ST_UTF8_TRAIL: u8 = 0x9c;

fn scan_control_string(bytes: &[u8], start: usize, allow_bel: bool) -> usize {
    let mut j = start;
    while j < bytes.len() {
        match bytes[j] {
            BEL if allow_bel => return j + 1,
            CAN | SUB => return j + 1,
            ST_UTF8_LEAD if bytes.get(j + 1) == Some(&ST_UTF8_TRAIL) => return j + 2,
            0x1b => {
                return match bytes.get(j + 1) {
                    Some(b'\\') => j + 2,
                    None => bytes.len(),
                    Some(_) => j,
                };
            }
            _ => j += 1,
        }
    }
    bytes.len()
}

pub(super) fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for part in AnsiIter::new(s) {
        if let AnsiPart::Text(chunk) = part {
            out.push_str(chunk);
        }
    }
    out
}

pub(crate) fn strip_ansi_if_present(s: &str) -> std::borrow::Cow<'_, str> {
    if memchr::memchr(0x1b, s.as_bytes()).is_some() {
        std::borrow::Cow::Owned(strip_ansi(s))
    } else {
        std::borrow::Cow::Borrowed(s)
    }
}

pub(super) fn ansi_runs(s: &str) -> Vec<AnsiRun> {
    let mut runs = Vec::new();
    let mut cur = String::new();
    let mut color: Option<Color> = None;
    let mut bold = false;
    for part in AnsiIter::new(s) {
        match part {
            AnsiPart::Text(chunk) => cur.push_str(chunk),
            AnsiPart::Sgr(params) => {
                let mut next_color = color;
                let mut next_bold = bold;
                apply_sgr(params, &mut next_color, &mut next_bold);
                if (next_color, next_bold) != (color, bold) {
                    if !cur.is_empty() {
                        runs.push(AnsiRun {
                            text: std::mem::take(&mut cur),
                            color,
                            bold,
                        });
                    }
                    color = next_color;
                    bold = next_bold;
                }
            }
        }
    }
    if !cur.is_empty() || runs.is_empty() {
        runs.push(AnsiRun {
            text: cur,
            color,
            bold,
        });
    }
    runs
}

fn apply_sgr(params: &str, color: &mut Option<Color>, bold: &mut bool) {
    if params.is_empty() {
        *color = None;
        *bold = false;
        return;
    }
    let mut it = params.split(';').peekable();
    while let Some(tok) = it.next() {
        match tok {
            "" | "0" => {
                *color = None;
                *bold = false;
            }
            "1" => *bold = true,
            "22" => *bold = false,
            "39" => *color = None,
            "38" => match it.peek().copied() {
                Some("5") => {
                    it.next();
                    if let Some(n) = it.next().and_then(|v| v.parse::<u8>().ok()) {
                        *color = Some(Color::Indexed(n));
                    }
                }
                Some("2") => {
                    it.next();
                    let r = it.next().and_then(|v| v.parse::<u8>().ok());
                    let g = it.next().and_then(|v| v.parse::<u8>().ok());
                    let b = it.next().and_then(|v| v.parse::<u8>().ok());
                    if let (Some(r), Some(g), Some(b)) = (r, g, b) {
                        *color = Some(Color::Rgb(r, g, b));
                    }
                }
                _ => {}
            },
            "48" | "58" => match it.peek().copied() {
                // Skip extended background / underline color args so numeric
                // channel values are not mistaken for foreground/bold SGR codes.
                Some("5") => {
                    it.next();
                    let _ = it.next();
                }
                Some("2") => {
                    it.next();
                    let _ = (it.next(), it.next(), it.next());
                }
                _ => {}
            },
            tok if tok.contains(':') => {
                let mut parts = tok.split(':');
                if parts.next() == Some("38") {
                    match parts.next() {
                        Some("5") => {
                            if let Some(n) = parts.next().and_then(|v| v.parse::<u8>().ok()) {
                                *color = Some(Color::Indexed(n));
                            }
                        }
                        Some("2") => {
                            let rest: Vec<&str> = parts.collect();
                            let rgb = match rest.as_slice() {
                                [r, g, b] => Some((*r, *g, *b)),
                                [_, r, g, b, ..] => Some((*r, *g, *b)),
                                _ => None,
                            };
                            if let Some((r, g, b)) = rgb
                                && let (Ok(r), Ok(g), Ok(b)) =
                                    (r.parse::<u8>(), g.parse::<u8>(), b.parse::<u8>())
                            {
                                *color = Some(Color::Rgb(r, g, b));
                            }
                        }
                        _ => {}
                    }
                }
            }
            other => {
                if let Some(c) = other.parse::<u8>().ok().and_then(ansi_16_color) {
                    *color = Some(c);
                }
            }
        }
    }
}

fn ansi_16_color(code: u8) -> Option<Color> {
    Some(match code {
        30 => theme::overlay0(),
        31 => theme::red(),
        32 => theme::green(),
        33 => theme::yellow(),
        34 => theme::blue(),
        35 => theme::mauve(),
        36 => theme::teal(),
        37 => theme::subtext1(),
        90 => theme::overlay1(),
        91 => theme::maroon(),
        92 => theme::green(),
        93 => theme::peach(),
        94 => theme::sapphire(),
        95 => theme::pink(),
        96 => theme::sky(),
        97 => theme::text(),
        _ => return None,
    })
}

pub(super) fn highlight_matches(line: Line<'static>, needle: &str) -> Line<'static> {
    if needle.is_empty() || line.spans.is_empty() {
        return line;
    }
    let full = line_text(&line);
    let ranges = match_ranges(&full, needle);
    if ranges.is_empty() {
        return line;
    }
    let hl = highlight_style();
    let line_style = line.style;
    let alignment = line.alignment;
    let mut spans = Vec::with_capacity(line.spans.len());
    let mut offset = 0usize;
    let mut range_idx = 0usize;
    for span in line.spans {
        let span_len = span.content.len();
        if span_len == 0 {
            continue;
        }
        let span_start = offset;
        let span_end = span_start + span_len;
        offset = span_end;

        while ranges.get(range_idx).is_some_and(|r| r.end <= span_start) {
            range_idx += 1;
        }
        if ranges.get(range_idx).is_none_or(|r| r.start >= span_end) {
            spans.push(span);
            continue;
        }

        let text: &str = span.content.as_ref();
        let mut cursor = span_start;
        while let Some(range) = ranges.get(range_idx) {
            if range.start >= span_end {
                break;
            }
            let hl_start = range.start.max(cursor);
            let hl_end = range.end.min(span_end);
            if hl_start > cursor {
                spans.push(Span::styled(
                    text[cursor - span_start..hl_start - span_start].to_string(),
                    span.style,
                ));
            }
            if hl_end > hl_start {
                spans.push(Span::styled(
                    text[hl_start - span_start..hl_end - span_start].to_string(),
                    hl,
                ));
            }
            cursor = hl_end;
            if range.end <= span_end {
                range_idx += 1;
            } else {
                break;
            }
        }
        if cursor < span_end {
            spans.push(Span::styled(
                text[cursor - span_start..].to_string(),
                span.style,
            ));
        }
    }
    Line {
        style: line_style,
        alignment,
        ..Line::from(spans)
    }
}

pub(super) fn line_text(line: &Line) -> String {
    line.spans.iter().map(|s| s.content.as_ref()).collect()
}

pub(super) fn clip_to_width(s: &str, max: usize) -> String {
    if s.width() <= max {
        return s.to_string();
    }
    if max == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut used = 0usize;
    for c in s.chars() {
        let w = c.width().unwrap_or(0);
        if used + w > max.saturating_sub(1) {
            break;
        }
        out.push(c);
        used += w;
    }
    out.push('…');
    out
}

#[cfg(test)]
mod wrap_parity_tests {
    use super::*;

    #[test]
    fn wrapped_height_matches_wrap_line_across_inputs_and_widths() {
        let samples = [
            "",
            "abc",
            "hello world 1234567890",
            "\x1b[31mred\x1b[0m plain \x1b[1;38;5;208morange\x1b[0m",
            "日本語テスト",
            "\x1b[32m日本語\x1b[0m + ASCII + café",
            "a\tb\x07c",
            "👩‍👩‍👧‍👦🎉ok",
            "ｶﾞｷﾞｸﾞ",
        ];
        for raw in samples {
            let line = Line::from(
                ansi_runs(raw)
                    .into_iter()
                    .map(|run| {
                        let mut style = Style::default();
                        if let Some(color) = run.color {
                            style = style.fg(color);
                        }
                        if run.bold {
                            style = style.add_modifier(Modifier::BOLD);
                        }
                        Span::styled(run.text, style)
                    })
                    .collect::<Vec<_>>(),
            );
            for width in 0..=16 {
                assert_eq!(
                    wrapped_height(raw, width),
                    wrap_line(line.clone(), width).len(),
                    "mismatch for {raw:?} at width {width}"
                );
            }
        }
    }
}

#[cfg(test)]
mod highlight_tests {
    use super::*;
    use ratatui::layout::Alignment;

    #[test]
    fn highlight_matches_spans_across_styled_and_multibyte_boundaries() {
        let red = Style::default().fg(Color::Red);
        let green = Style::default().fg(Color::Green);
        let blue = Style::default().fg(Color::Blue);
        let line_style = Style::default().bg(Color::Black);
        let hl = highlight_style();

        let line = Line {
            style: line_style,
            alignment: Some(Alignment::Right),
            ..Line::from(vec![
                Span::styled("ab", red),
                Span::styled("cd", green),
                Span::styled("ef", blue),
            ])
        };
        let highlighted = highlight_matches(line, "BCDE");
        assert_eq!(highlighted.style, line_style);
        assert_eq!(highlighted.alignment, Some(Alignment::Right));
        let got: Vec<(&str, Style)> = highlighted
            .spans
            .iter()
            .map(|s| (s.content.as_ref(), s.style))
            .collect();
        assert_eq!(
            got,
            vec![("a", red), ("b", hl), ("cd", hl), ("e", hl), ("f", blue),]
        );

        let utf8 = Line::from(vec![
            Span::styled("日本語", red),
            Span::styled("Café", green),
            Span::styled("テスト", blue),
        ]);
        let highlighted_utf8 = highlight_matches(utf8, "語caféテ");
        let got_utf8: Vec<(&str, Style)> = highlighted_utf8
            .spans
            .iter()
            .map(|s| (s.content.as_ref(), s.style))
            .collect();
        assert_eq!(
            got_utf8,
            vec![
                ("日本", red),
                ("語", hl),
                ("Café", hl),
                ("テ", hl),
                ("スト", blue),
            ]
        );
    }
}
