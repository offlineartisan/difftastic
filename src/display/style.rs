//! Apply colours and styling to strings.

use std::cmp::{max, min};
use std::fmt::{self, Write as _};

use line_numbers::{LineNumber, SingleLineSpan};
use owo_colors::{OwoColorize, Style};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::constants::Side;
use crate::hash::DftHashMap;
use crate::lines::{byte_len, split_on_newlines};
use crate::options::DisplayOptions;
use crate::parse::syntax::{AtomKind, MatchKind, MatchedPos, StringKind, TokenKind};
use crate::summary::FileFormat;

#[derive(Clone, Copy, Debug)]
pub(crate) enum BackgroundColor {
    Dark,
    Light,
}

impl BackgroundColor {
    pub(crate) fn is_dark(self) -> bool {
        matches!(self, Self::Dark)
    }
}

/// Find the largest byte offset in `s` that gives the longest
/// starting substring whose display width does not exceed `width`,
/// resuming from a prefix `s[..start_offset]` whose display width is
/// already known to be `current_width <= width`.
///
/// If `s` contains full-width Unicode characters, or emoji, or tabs,
/// its display width may be less than `width`.
fn byte_offset_for_width_from(
    s: &str,
    start_offset: usize,
    mut current_width: usize,
    width: usize,
    tab_width: usize,
) -> usize {
    let mut current_offset = start_offset;

    for (rel_offset, ch) in s[start_offset..].char_indices() {
        current_offset = start_offset + rel_offset;

        let char_width = if ch == '\t' {
            tab_width
        } else {
            ch.width().unwrap_or(0)
        };
        current_width += char_width;

        if current_width > width {
            break;
        }
    }

    current_offset
}

/// Write `count` ASCII space characters to `out` without allocating.
fn write_spaces(out: &mut impl fmt::Write, mut count: usize) -> fmt::Result {
    const SPACES: &str = "                                                                ";
    while count >= SPACES.len() {
        out.write_str(SPACES)?;
        count -= SPACES.len();
    }
    if count > 0 {
        out.write_str(&SPACES[..count])?;
    }
    Ok(())
}

/// Append `count` ASCII space characters to `out` without allocating.
fn push_spaces(out: &mut String, count: usize) {
    let _ = write_spaces(out, count);
}

/// Adapter that formats a `&str` with each `'\t'` expanded to `tab_width`
/// spaces without allocating.
struct TabsAsSpaces<'a>(&'a str, usize);

impl fmt::Display for TabsAsSpaces<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut first = true;
        for part in self.0.split('\t') {
            if !first {
                write_spaces(f, self.1)?;
            }
            first = false;
            f.write_str(part)?;
        }
        Ok(())
    }
}

fn push_str_replace_tabs_unchecked(out: &mut String, s: &str, tab_width: usize) {
    let mut first = true;
    for part in s.split('\t') {
        if !first {
            push_spaces(out, tab_width);
        }
        first = false;
        out.push_str(part);
    }
}

/// Append `s` to `out`, expanding each `'\t'` to `tab_width` spaces without
/// intermediate allocations.
fn push_str_replace_tabs(out: &mut String, s: &str, tab_width: usize) {
    if !s.contains('\t') {
        out.push_str(s);
        return;
    }

    push_str_replace_tabs_unchecked(out, s, tab_width);
}

/// Append `s` to `out` wrapped in `style`'s ANSI escape codes (if non-plain)
/// without allocating an intermediate `String`.
fn push_styled_str(out: &mut String, s: &str, style: Style) {
    if style.is_plain() {
        out.push_str(s);
    } else {
        let _ = write!(out, "{}", s.style(style));
    }
}

/// Append `s` to `out` with tabs expanded to `tab_width` spaces and wrapped
/// in `style`'s ANSI escape codes (if non-plain), without intermediate
/// allocations.
fn push_styled_replace_tabs(out: &mut String, s: &str, style: Style, tab_width: usize) {
    if style.is_plain() {
        push_str_replace_tabs(out, s, tab_width);
    } else if !s.contains('\t') {
        let _ = write!(out, "{}", s.style(style));
    } else {
        let _ = write!(out, "{}", TabsAsSpaces(s, tab_width).style(style));
    }
}

fn substring_by_byte(s: &str, start: usize, end: usize) -> &str {
    &s[start..end]
}

pub(crate) fn width_respecting_tabs(s: &str, tab_width: usize) -> usize {
    if tab_width >= 1 {
        let mut width = 0;
        let mut all_printable_ascii_or_tab = true;
        for &b in s.as_bytes() {
            if b.wrapping_sub(b' ') < (0x7f - b' ') {
                width += 1;
            } else if b == b'\t' {
                width += tab_width;
            } else {
                all_printable_ascii_or_tab = false;
                break;
            }
        }
        if all_printable_ascii_or_tab {
            return width;
        }
    }

    let display_width = s.width();

    let tab_count = s.as_bytes().iter().filter(|&&b| b == b'\t').count();
    // "\t".width() is 1 on 0.1.13 and 0.2.x of unicode-width, but
    // "\t".width() is 0 on <=0.1.12 and 0.1.14 of unicode-width. Be
    // defensive against both cases.
    let tab_display_width_extra = tab_count * (tab_width - "\t".width());

    display_width + tab_display_width_extra
}

/// Split a string into parts whose display length does not
/// exceed `max_width`.
///
/// If any part has a display width less than `max_width`, also
/// specify the number of spaces required to pad the part to reach the
/// desired width.
///
/// ```
/// split_string_by_width("fooba", 3, TAB_WIDTH) // vec![("foo", 0), ("ba", 1)]
/// ```
fn split_string_by_width(s: &str, max_width: usize, tab_width: usize) -> Vec<(&str, usize)> {
    let mut parts: Vec<(&str, usize)> = if max_width > 0 && s.len() > max_width {
        Vec::with_capacity(s.len() / max_width + 1)
    } else {
        Vec::with_capacity(1)
    };
    let mut s = s;

    loop {
        // Fast path for printable ASCII and tabs: scan bytes once to compute
        // both the split offset and exact display width without walking the
        // remaining string or calling into `unicode-width`.
        let mut ascii_prefix_offset = 0;
        let mut ascii_prefix_width = 0;
        if tab_width >= 1 {
            let bytes = s.as_bytes();
            let mut offset = 0;
            let mut current_width = 0;
            let mut split_here = false;
            let mut hit_non_ascii_or_ctrl = false;

            while offset < bytes.len() {
                let b = bytes[offset];
                let char_width = if b.wrapping_sub(b' ') < (0x7f - b' ') {
                    1
                } else if b == b'\t' {
                    tab_width
                } else {
                    hit_non_ascii_or_ctrl = true;
                    break;
                };

                if current_width + char_width > max_width {
                    split_here = true;
                    break;
                }

                current_width += char_width;
                offset += 1;
            }

            if split_here {
                let part = substring_by_byte(s, 0, offset);
                s = substring_by_byte(s, offset, s.len());
                parts.push((part, max_width - current_width));
                continue;
            } else if !hit_non_ascii_or_ctrl {
                if parts.is_empty() || !s.is_empty() {
                    parts.push((s, max_width - current_width));
                }
                break;
            }

            ascii_prefix_offset = offset;
            ascii_prefix_width = current_width;
        }

        // General path for non-ASCII UTF-8 and control characters.
        //
        // Optimisation: width_respecting_tabs() walks the whole string,
        // which is slow when we have files with massive lines.
        //
        // A single character (grapheme) in UTF-8 can be 1, 2, 3 or 4
        // bytes. Ignoring control characters, an n-byte UTF-8 string
        // has a display width of at least n/4 characters. Check that case
        // first, because it's a cheap conservative calculation.
        let needs_split = if s.len() / 4 > max_width {
            true
        } else {
            let remaining_width = width_respecting_tabs(s, tab_width);
            if remaining_width > max_width {
                true
            } else {
                if parts.is_empty() || !s.is_empty() {
                    parts.push((s, max_width - remaining_width));
                }
                false
            }
        };

        if !needs_split {
            break;
        }

        let offset = byte_offset_for_width_from(
            s,
            ascii_prefix_offset,
            ascii_prefix_width,
            max_width,
            tab_width,
        );

        let part = substring_by_byte(s, 0, offset);
        s = substring_by_byte(s, offset, s.len());

        let part_width = width_respecting_tabs(part, tab_width);
        let padding = max_width.saturating_sub(part_width);
        parts.push((part, padding));
    }

    parts
}

/// Return a copy of `src` with all the tab characters replaced by
/// `tab_width` spaces.
pub(crate) fn replace_tabs(src: &str, tab_width: usize) -> String {
    if !src.contains('\t') {
        return src.to_owned();
    }

    let mut res = String::with_capacity(src.len());
    push_str_replace_tabs_unchecked(&mut res, src, tab_width);
    res
}

/// Replace all tab characters in `src` with `tab_width` spaces, returning
/// `src` unchanged without reallocating when it contains no tabs.
pub(crate) fn replace_tabs_owned(src: String, tab_width: usize) -> String {
    if !src.contains('\t') {
        return src;
    }

    replace_tabs(&src, tab_width)
}

/// Split `line` (from the source code) into multiple lines of
/// `max_len` (i.e. word wrapping), and apply `styles` to each part
/// according to its original position in `line`.
pub(crate) fn split_and_apply(
    line: &str,
    max_len: usize,
    tab_width: usize,
    styles: &[(SingleLineSpan, Style)],
    side: Side,
) -> Vec<String> {
    assert!(
        max_len > 0,
        "Splitting lines into pieces of length 0 will never terminate"
    );
    assert!(
        max_len > tab_width,
        "Parts must be big enough to hold at least one tab (max_len = {} tab_width = {})",
        max_len,
        tab_width
    );

    let line_parts = split_string_by_width(line, max_len, tab_width);

    if styles.is_empty() {
        return line_parts
            .into_iter()
            .map(|(part, pad)| {
                let extra_pad = if matches!(side, Side::Left) { pad } else { 0 };
                let mut res = String::with_capacity(part.len() + extra_pad);
                push_str_replace_tabs(&mut res, part, tab_width);

                if matches!(side, Side::Left) {
                    push_spaces(&mut res, pad);
                }
                res
            })
            .collect();
    }

    let mut styled_parts = Vec::with_capacity(line_parts.len());
    let mut part_start = 0;
    let mut style_idx = 0;

    for (line_part, pad) in line_parts {
        let part_len = byte_len(line_part);
        let part_end = part_start + part_len;

        // Skip prefix spans that end at or before `part_start`. When
        // `part_len > 0`, any prefix span with `start_col <= end_col <=
        // part_start` cannot trigger the `start_col >= part_end` break or
        // emit output for this part, and leaves `prev_style_end <= part_start`.
        if part_len > 0 {
            while style_idx < styles.len() {
                let span = styles[style_idx].0;
                if span.start_col <= span.end_col && span.end_col as usize <= part_start {
                    style_idx += 1;
                } else {
                    break;
                }
            }
        }

        let extra_pad = if matches!(side, Side::Left) { pad } else { 0 };
        let style_slack =
            if style_idx < styles.len() && (styles[style_idx].0.start_col as usize) < part_end {
                16
            } else {
                0
            };
        let mut res = String::with_capacity(part_len + extra_pad + style_slack);

        let mut prev_style_end = part_start;
        for (span, style) in &styles[style_idx..] {
            let start_col = span.start_col as usize;
            let end_col = span.end_col as usize;

            // The remaining spans are beyond the end of this line_part.
            if start_col >= part_end {
                break;
            }

            // If there's an unstyled gap before the next span.
            if start_col > part_start && prev_style_end < start_col {
                // Then append that text without styling.
                let unstyled_start = max(prev_style_end, part_start);
                push_str_replace_tabs(
                    &mut res,
                    substring_by_byte(
                        line_part,
                        unstyled_start - part_start,
                        start_col - part_start,
                    ),
                    tab_width,
                );
            }

            // Apply style to the substring in this span.
            if end_col > part_start {
                let span_s = substring_by_byte(
                    line_part,
                    start_col.saturating_sub(part_start),
                    min(part_len, end_col - part_start),
                );
                push_styled_replace_tabs(&mut res, span_s, *style, tab_width);
            }
            prev_style_end = end_col;
        }

        // Ensure that prev_style_end is at least at the start of this
        // line_part.
        if prev_style_end < part_start {
            prev_style_end = part_start;
        }

        // Unstyled text after the last span.
        if prev_style_end < part_end {
            push_str_replace_tabs(
                &mut res,
                substring_by_byte(line_part, prev_style_end - part_start, part_len),
                tab_width,
            );
        }

        if matches!(side, Side::Left) {
            push_spaces(&mut res, pad);
        }

        styled_parts.push(res);
        part_start = part_end;
    }

    styled_parts
}

/// Append `line` with styles applied to all the spans specified into
/// `styled_line`.
fn apply_line_into(styled_line: &mut String, line: &str, styles: &[(SingleLineSpan, Style)]) {
    let line_bytes = byte_len(line);
    let mut i = 0;
    for (span, style) in styles {
        let start_col = span.start_col as usize;
        let end_col = span.end_col as usize;

        // The remaining spans are beyond the end of this line. This
        // occurs when we truncate the line to fit on the display.
        if start_col >= line_bytes {
            break;
        }

        // Unstyled text before the next span.
        if i < start_col {
            styled_line.push_str(substring_by_byte(line, i, start_col));
        }

        // Apply style to the substring in this span.
        let span_s = substring_by_byte(line, start_col, min(line_bytes, end_col));
        push_styled_str(styled_line, span_s, *style);
        i = end_col;
    }

    // Unstyled text after the last span.
    if i < line_bytes {
        styled_line.push_str(substring_by_byte(line, i, line_bytes));
    }
}

fn group_by_line(
    ranges: &[(SingleLineSpan, Style)],
) -> DftHashMap<LineNumber, Vec<(SingleLineSpan, Style)>> {
    let mut ranges_by_line: DftHashMap<_, Vec<_>> = DftHashMap::default();
    for range in ranges {
        ranges_by_line.entry(range.0.line).or_default().push(*range);
    }

    ranges_by_line
}

/// Apply the `Style`s to the spans specified. Return a vec of the
/// styled strings, including trailing newlines.
///
/// Tolerant against lines in `s` being shorter than the spans.
fn style_lines(lines: &[&str], styles: &[(SingleLineSpan, Style)]) -> Vec<String> {
    let mut styled_lines = Vec::with_capacity(lines.len());

    // Fast path when `styles` are already ordered by line number (the common
    // case outside `--ignore-comments`): walk a slice cursor directly without
    // building a per-line hash map of `Vec`s.
    if styles.windows(2).all(|w| w[0].0.line <= w[1].0.line) {
        let mut cursor = 0;
        for (i, line) in lines.iter().enumerate() {
            let line_num: LineNumber = (i as u32).into();
            while cursor < styles.len() && styles[cursor].0.line < line_num {
                cursor += 1;
            }
            let start = cursor;
            while cursor < styles.len() && styles[cursor].0.line == line_num {
                cursor += 1;
            }
            let ranges = &styles[start..cursor];
            let styled_count = ranges.iter().filter(|(_, s)| !s.is_plain()).count();
            let mut styled_line = String::with_capacity(line.len() + 1 + styled_count * 12);
            if !ranges.is_empty() {
                apply_line_into(&mut styled_line, line, ranges);
            } else {
                styled_line.push_str(line);
            }
            styled_line.push('\n');
            styled_lines.push(styled_line);
        }
        return styled_lines;
    }

    let mut ranges_by_line = group_by_line(styles);

    for (i, line) in lines.iter().enumerate() {
        let ranges = ranges_by_line.remove::<LineNumber>(&(i as u32).into());
        let styled_count = ranges
            .as_deref()
            .map_or(0, |r| r.iter().filter(|(_, s)| !s.is_plain()).count());
        let mut styled_line = String::with_capacity(line.len() + 1 + styled_count * 12);
        if let Some(ranges) = ranges {
            apply_line_into(&mut styled_line, line, &ranges);
        } else {
            styled_line.push_str(line);
        }
        styled_line.push('\n');
        styled_lines.push(styled_line);
    }
    styled_lines
}

pub(crate) fn novel_style(style: Style, side: Side, background: BackgroundColor) -> Style {
    if background.is_dark() {
        match side {
            Side::Left => style.bright_red(),
            Side::Right => style.bright_green(),
        }
    } else {
        match side {
            Side::Left => style.red(),
            Side::Right => style.green(),
        }
    }
}

/// Compute styles for `mps`, merging adjacent spans with the same style on
/// the same line so that the output has minimal ANSI escape codes and matches
/// `compare.expected` hashes.
pub(crate) fn color_positions(
    side: Side,
    background: BackgroundColor,
    syntax_highlight: bool,
    file_format: &FileFormat,
    mps: &[MatchedPos],
) -> Vec<(SingleLineSpan, Style)> {
    let mut merged: Vec<(SingleLineSpan, Style)> = Vec::with_capacity(mps.len());
    let mut prev_item: Option<(SingleLineSpan, Style)> = None;
    for mp in mps {
        let mut style = Style::new();
        match mp.kind {
            MatchKind::UnchangedToken { highlight, .. } | MatchKind::Ignored { highlight } => {
                if syntax_highlight {
                    if let TokenKind::Atom(atom_kind) = highlight {
                        match atom_kind {
                            AtomKind::String(StringKind::StringLiteral) => {
                                style = if background.is_dark() {
                                    style.bright_magenta()
                                } else {
                                    style.magenta()
                                };
                            }
                            AtomKind::String(StringKind::Text) => {}
                            AtomKind::Comment => {
                                style = style.italic();
                                style = if background.is_dark() {
                                    style.bright_blue()
                                } else {
                                    style.blue()
                                };
                            }
                            AtomKind::Keyword | AtomKind::Type => {
                                style = style.bold();
                            }
                            AtomKind::TreeSitterError => style = style.purple(),
                            AtomKind::Normal | AtomKind::CanIgnore => {}
                        }
                    }
                }
            }
            MatchKind::Novel { highlight, .. } => {
                style = novel_style(style, side, background);
                if syntax_highlight
                    && matches!(
                        highlight,
                        TokenKind::Delimiter
                            | TokenKind::Atom(AtomKind::Keyword)
                            | TokenKind::Atom(AtomKind::Type)
                    )
                {
                    style = style.bold();
                }
                if matches!(highlight, TokenKind::Atom(AtomKind::Comment)) {
                    style = style.italic();
                }
            }
            MatchKind::NovelWord { highlight } => {
                style = novel_style(style, side, background).bold();

                // Underline novel words inside comments in code, but
                // don't apply it to every single line in plaintext.
                if matches!(file_format, FileFormat::SupportedLanguage(_)) {
                    style = style.underline();
                }

                if syntax_highlight && matches!(highlight, TokenKind::Atom(AtomKind::Comment)) {
                    style = style.italic();
                }
            }
            MatchKind::UnchangedPartOfNovelItem { highlight, .. } => {
                style = novel_style(style, side, background);
                if syntax_highlight && matches!(highlight, TokenKind::Atom(AtomKind::Comment)) {
                    style = style.italic();
                }
            }
        };

        let span = mp.pos;
        match prev_item.take() {
            Some((mut prev_span, prev_style)) => {
                if prev_style == style
                    && prev_span.line == span.line
                    && prev_span.end_col == span.start_col
                {
                    prev_span.end_col = span.end_col;
                    prev_item = Some((prev_span, style));
                } else {
                    merged.push((prev_span, prev_style));
                    prev_item = Some((span, style));
                }
            }
            None => {
                prev_item = Some((span, style));
            }
        }
    }

    if let Some(last_item) = prev_item {
        merged.push(last_item);
    }

    merged
}

pub(crate) fn apply_colors(
    s: &str,
    side: Side,
    syntax_highlight: bool,
    file_format: &FileFormat,
    background: BackgroundColor,
    mps: &[MatchedPos],
) -> Vec<String> {
    let styles = color_positions(side, background, syntax_highlight, file_format, mps);
    let lines = split_on_newlines(s).collect::<Vec<_>>();
    style_lines(&lines, &styles)
}

fn apply_header_color(
    s: &str,
    use_color: bool,
    background: BackgroundColor,
    hunk_num: usize,
) -> String {
    if use_color {
        if hunk_num != 1 {
            s.to_owned()
        } else if background.is_dark() {
            s.bright_yellow().to_string()
        } else {
            s.yellow().to_string()
        }
        .bold()
        .to_string()
    } else {
        s.to_owned()
    }
}

/// Style `s` as a warning and write to stderr.
pub(crate) fn print_warning(s: &str, display_options: &DisplayOptions) {
    let prefix = if display_options.use_color {
        if display_options.background_color.is_dark() {
            "warning: ".bright_yellow().to_string()
        } else {
            "warning: ".yellow().to_string()
        }
        .bold()
        .to_string()
    } else {
        "warning: ".to_owned()
    };

    eprint!("{}", prefix);
    eprint!("{}\n\n", s);
}

/// Style `s` as an error and write to stderr.
pub(crate) fn print_error(s: &str, use_color: bool) {
    // TODO: this is inconsistent with print_warning regarding
    // arguments and trailing whitespace.
    let prefix = if use_color {
        "error: ".red().bold().to_string()
    } else {
        "error: ".to_owned()
    };

    eprintln!("{}{}", prefix, s);
}

pub(crate) fn apply_line_number_color(
    s: &str,
    is_novel: bool,
    side: Side,
    display_options: &DisplayOptions,
) -> String {
    if display_options.use_color {
        let mut style = Style::new();

        // The goal here is to choose a style for line numbers that is
        // visually distinct from content.
        if is_novel {
            // For changed lines, show the line number as red/green
            // and bold. This works well for syntactic diffs, where
            // most content is not bold.
            style = novel_style(style, side, display_options.background_color).bold();
        } else {
            // For unchanged lines, dim the line numbers so it's
            // clearly separate from the content.
            style = style.dimmed()
        }

        s.style(style).to_string()
    } else {
        s.to_owned()
    }
}

pub(crate) fn header(
    display_path: &str,
    extra_info: Option<&String>,
    hunk_num: usize,
    hunk_total: usize,
    file_format: &FileFormat,
    display_options: &DisplayOptions,
) -> String {
    let divider = if hunk_total == 1 {
        "".to_owned()
    } else {
        format!("{}/{} --- ", hunk_num, hunk_total)
    };

    let display_path_pretty = apply_header_color(
        display_path,
        display_options.use_color,
        display_options.background_color,
        hunk_num,
    );

    let mut trailer = format!(" --- {}{}", divider, file_format);
    if display_options.use_color {
        trailer = trailer.dimmed().to_string();
    }

    match extra_info {
        Some(extra_info) if hunk_num == 1 => {
            let mut extra_info = extra_info.clone();
            if display_options.use_color {
                extra_info = extra_info.dimmed().to_string();
            }

            format!("{}{}\n{}", display_path_pretty, trailer, extra_info)
        }
        _ => {
            format!("{}{}", display_path_pretty, trailer)
        }
    }
}

#[cfg(test)]
mod tests {
    const TAB_WIDTH: usize = 2;

    use pretty_assertions::assert_eq;

    use super::*;

    #[test]
    fn split_string_simple() {
        assert_eq!(
            split_string_by_width("fooba", 3, TAB_WIDTH),
            vec![("foo", 0), ("ba", 1)]
        );
    }

    /// Widths must match the columns occupied once tabs are expanded,
    /// otherwise side-by-side display pads the left column wrongly.
    #[test]
    fn test_width_respecting_tabs() {
        for tab_width in [1, 2, 4, 8] {
            for s in ["", "x", "\t", "\tx", "\t\tx", "x\ty\tz", "\t一个\t"] {
                assert_eq!(
                    width_respecting_tabs(s, tab_width),
                    replace_tabs(s, tab_width).width(),
                    "width of {:?} with tab width {}",
                    s,
                    tab_width
                );
            }
        }
    }

    #[test]
    fn split_string_unicode() {
        assert_eq!(
            split_string_by_width("ab📦def", 4, TAB_WIDTH),
            vec![("ab📦", 0), ("def", 1)]
        );
    }

    #[test]
    fn test_combining_char() {
        assert_eq!(
            split_string_by_width("aabbcc\u{300}x", 6, TAB_WIDTH),
            vec![("aabbcc\u{300}", 0), ("x", 5)],
        );
    }

    #[test]
    fn split_string_cjk() {
        assert_eq!(
            split_string_by_width("一个汉字两列宽", 8, TAB_WIDTH),
            vec![("一个汉字", 0), ("两列宽", 2)]
        );
    }

    #[test]
    fn split_string_cjk2() {
        assert_eq!(
            split_string_by_width("你好啊", 5, TAB_WIDTH),
            vec![("你好", 1), ("啊", 3)]
        );
    }

    #[test]
    fn test_split_and_apply() {
        let res = split_and_apply(
            "foo",
            3,
            TAB_WIDTH,
            &[(
                SingleLineSpan {
                    line: 0.into(),
                    start_col: 0,
                    end_col: 3,
                },
                Style::new(),
            )],
            Side::Left,
        );
        assert_eq!(res, vec!["foo"])
    }

    #[test]
    fn test_split_and_apply_trailing_text() {
        let res = split_and_apply(
            "foobar",
            6,
            TAB_WIDTH,
            &[(
                SingleLineSpan {
                    line: 0.into(),
                    start_col: 0,
                    end_col: 3,
                },
                Style::new(),
            )],
            Side::Left,
        );
        assert_eq!(res, vec!["foobar"])
    }

    #[test]
    fn test_split_and_apply_gap_between_styles_on_wrap_boundary() {
        let res = split_and_apply(
            "foobar",
            3,
            TAB_WIDTH,
            &[
                (
                    SingleLineSpan {
                        line: 0.into(),
                        start_col: 0,
                        end_col: 2,
                    },
                    Style::new(),
                ),
                (
                    SingleLineSpan {
                        line: 0.into(),
                        start_col: 4,
                        end_col: 6,
                    },
                    Style::new(),
                ),
            ],
            Side::Left,
        );
        assert_eq!(res, vec!["foo", "bar"])
    }

    #[test]
    fn test_split_and_apply_trailing_text_newline() {
        let res = split_and_apply(
            "foobar      ",
            6,
            TAB_WIDTH,
            &[(
                SingleLineSpan {
                    line: 0.into(),
                    start_col: 0,
                    end_col: 3,
                },
                Style::new(),
            )],
            Side::Left,
        );
        assert_eq!(res, vec!["foobar", "      "])
    }

    #[test]
    fn test_replace_tabs_and_owned() {
        for tab_width in [1, 2, 4, 8, 70] {
            let spaces = " ".repeat(tab_width);
            for s in [
                "",
                "plain ascii text",
                "\t",
                "\t\t",
                "a\tb\tc",
                "\tleading",
                "trailing\t",
            ] {
                let expected = s.replace('\t', &spaces);
                assert_eq!(replace_tabs(s, tab_width), expected);

                let owned = s.to_owned();
                let orig_ptr = owned.as_ptr();
                let replaced = replace_tabs_owned(owned, tab_width);
                assert_eq!(replaced, expected);
                if !s.contains('\t') {
                    assert_eq!(replaced.as_ptr(), orig_ptr);
                }
            }
        }
    }

    #[test]
    fn test_width_respecting_tabs_control_and_unicode() {
        let samples = [
            "",
            "printable ascii 0123456789!~",
            "a\tb\tc",
            "\x00",
            "a\x07b",
            "a\r\nb",
            "\x7f",
            "a\u{300}b",
            "漢字\tテスト",
            "👨‍👩‍👧",
            "#\u{fe0f}\u{20e3}",
        ];
        for tab_width in [1, 2, 4, 8] {
            for s in samples {
                let tab_count = s.matches('\t').count();
                let expected = s.width() + tab_count * (tab_width - "\t".width());
                assert_eq!(
                    width_respecting_tabs(s, tab_width),
                    expected,
                    "width mismatch for {:?} with tab_width {}",
                    s,
                    tab_width
                );
            }
        }
    }

    #[test]
    fn test_split_string_by_width_edge_cases() {
        assert_eq!(split_string_by_width("", 5, 4), vec![("", 5)]);
        assert_eq!(
            split_string_by_width("ab\tcd", 4, 4),
            vec![("ab", 2), ("\t", 0), ("cd", 2)]
        );
        assert_eq!(
            split_string_by_width("a\tbc", 5, 4),
            vec![("a\t", 0), ("bc", 3)]
        );

        // Combining mark right at the wrap boundary must stay with the base char.
        let combining = format!("{}\u{300}z", "a".repeat(80));
        let expected_head = format!("{}\u{300}", "a".repeat(80));
        assert_eq!(
            split_string_by_width(&combining, 80, 4),
            vec![(expected_head.as_str(), 0), ("z", 79)]
        );

        // Long line with scattered non-ASCII exercises resuming after the ASCII prefix.
        let long_mixed = format!("{}é{}", "a".repeat(10), "b".repeat(40));
        let parts = split_string_by_width(&long_mixed, 12, 4);
        assert_eq!(parts[0], ("aaaaaaaaaaéb", 0));
        assert_eq!(
            parts.iter().map(|(p, _)| *p).collect::<String>(),
            long_mixed
        );

        // Control chars and ZWJ emoji follow the unicode-width fallback.
        assert_eq!(
            split_string_by_width("ab\x00cd", 3, 2),
            vec![("ab\x00c", 0), ("d", 2)]
        );
        assert_eq!(split_string_by_width("ab👨‍👩‍👧", 6, 2), vec![("ab👨‍👩‍👧", 2)]);
    }

    #[test]
    fn test_split_and_apply_empty_styles_sides_and_large_pad() {
        let left = split_and_apply("a\tb", 70, 4, &[], Side::Left);
        assert_eq!(left, vec![format!("a    b{}", " ".repeat(64))]);

        let right = split_and_apply("a\tb", 70, 4, &[], Side::Right);
        assert_eq!(right, vec!["a    b"]);

        assert_eq!(
            split_and_apply("hello", 3, 2, &[], Side::Left),
            vec!["hel", "lo "]
        );
        assert_eq!(
            split_and_apply("hello", 3, 2, &[], Side::Right),
            vec!["hel", "lo"]
        );
    }

    #[test]
    fn test_split_and_apply_colored_multiline_and_tabs() {
        let red = Style::new().bright_red().bold();
        let green = Style::new().green();
        let italic = Style::new().italic();
        let line = "a\tbc\tdf\tghij";
        let styles = [
            (
                SingleLineSpan {
                    line: 0.into(),
                    start_col: 0,
                    end_col: 3,
                },
                red,
            ),
            (
                SingleLineSpan {
                    line: 0.into(),
                    start_col: 5,
                    end_col: 9,
                },
                green,
            ),
            (
                SingleLineSpan {
                    line: 0.into(),
                    start_col: 10,
                    end_col: 12,
                },
                italic,
            ),
        ];

        let got = split_and_apply(line, 4, 2, &styles, Side::Left);
        let expected = vec![
            format!("{}", "a  b".style(red)),
            format!("c  {}", "d".style(green)),
            format!("{}", "f  g".style(green)),
            format!("h{} ", "ij".style(italic)),
        ];
        assert_eq!(got, expected);
    }

    #[test]
    fn test_split_and_apply_unsorted_and_overlapping_spans() {
        let red = Style::new().red();
        let blue = Style::new().blue();
        let bold = Style::new().bold();
        let line = "0123456789abcdef";
        // Unsorted spans matching `--ignore-comments` appending comment spans
        // at the end of a line's style list, plus a crossing span.
        let styles = [
            (
                SingleLineSpan {
                    line: 0.into(),
                    start_col: 0,
                    end_col: 2,
                },
                red,
            ),
            (
                SingleLineSpan {
                    line: 0.into(),
                    start_col: 6,
                    end_col: 12,
                },
                blue,
            ),
            (
                SingleLineSpan {
                    line: 0.into(),
                    start_col: 2,
                    end_col: 5,
                },
                bold,
            ),
            (
                SingleLineSpan {
                    line: 0.into(),
                    start_col: 13,
                    end_col: 16,
                },
                red,
            ),
        ];

        // Reference implementation restarting from index 0 on every part.
        let parts = split_string_by_width(line, 4, 2);
        let mut expected = Vec::new();
        let mut part_start = 0;
        for (line_part, pad) in parts {
            let part_len = byte_len(line_part);
            let part_end = part_start + part_len;
            let mut res = String::new();
            let mut prev_style_end = part_start;
            for (span, style) in &styles {
                let start_col = span.start_col as usize;
                let end_col = span.end_col as usize;
                if start_col >= part_end {
                    break;
                }
                if start_col > part_start && prev_style_end < start_col {
                    let unstyled_start = max(prev_style_end, part_start);
                    res.push_str(&replace_tabs(
                        substring_by_byte(
                            line_part,
                            unstyled_start - part_start,
                            start_col - part_start,
                        ),
                        2,
                    ));
                }
                if end_col > part_start {
                    let span_s = replace_tabs(
                        substring_by_byte(
                            line_part,
                            start_col.saturating_sub(part_start),
                            min(part_len, end_col - part_start),
                        ),
                        2,
                    );
                    res.push_str(&span_s.style(*style).to_string());
                }
                prev_style_end = end_col;
            }
            if prev_style_end < part_start {
                prev_style_end = part_start;
            }
            if prev_style_end < part_end {
                res.push_str(&replace_tabs(
                    substring_by_byte(line_part, prev_style_end - part_start, part_len),
                    2,
                ));
            }
            res.push_str(&" ".repeat(pad));
            expected.push(res);
            part_start = part_end;
        }

        assert_eq!(split_and_apply(line, 4, 2, &styles, Side::Left), expected);
    }

    #[test]
    fn test_style_lines_sorted_and_unsorted_and_color_positions_merge() {
        let lines = ["alpha", "beta", "gamma"];
        let red = Style::new().red();
        let bold = Style::new().bold();

        let sorted_styles = [
            (
                SingleLineSpan {
                    line: 0.into(),
                    start_col: 0,
                    end_col: 2,
                },
                red,
            ),
            (
                SingleLineSpan {
                    line: 2.into(),
                    start_col: 1,
                    end_col: 5,
                },
                bold,
            ),
        ];
        let unsorted_styles = [sorted_styles[1], sorted_styles[0]];

        let expected = vec![
            format!("{}pha\n", "al".style(red)),
            "beta\n".to_owned(),
            format!("g{}\n", "amma".style(bold)),
        ];
        assert_eq!(style_lines(&lines, &sorted_styles), expected);
        assert_eq!(style_lines(&lines, &unsorted_styles), expected);

        // Verify adjacent same-style spans merge while separated/different spans do not.
        let mps = [
            MatchedPos {
                kind: MatchKind::Novel {
                    highlight: TokenKind::Atom(AtomKind::Normal),
                },
                pos: SingleLineSpan {
                    line: 0.into(),
                    start_col: 0,
                    end_col: 2,
                },
            },
            MatchedPos {
                kind: MatchKind::Novel {
                    highlight: TokenKind::Atom(AtomKind::Normal),
                },
                pos: SingleLineSpan {
                    line: 0.into(),
                    start_col: 2,
                    end_col: 5,
                },
            },
            MatchedPos {
                kind: MatchKind::Novel {
                    highlight: TokenKind::Atom(AtomKind::Normal),
                },
                pos: SingleLineSpan {
                    line: 0.into(),
                    start_col: 6,
                    end_col: 8,
                },
            },
        ];
        let merged = color_positions(
            Side::Left,
            BackgroundColor::Dark,
            true,
            &FileFormat::PlainText,
            &mps,
        );
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].0.start_col, 0);
        assert_eq!(merged[0].0.end_col, 5);
        assert_eq!(merged[1].0.start_col, 6);
        assert_eq!(merged[1].0.end_col, 8);
    }
}
