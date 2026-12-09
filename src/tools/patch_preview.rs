//! Bounded, human-facing unified diffs for successful workspace writes.
//!
//! Source controls are never copied to the preview: C0/DEL use Unicode
//! control pictures, while C1, bidi, and zero-width formatting controls use
//! visible `⟦U+XXXX NAME⟧` labels. Printable source text, including literal
//! backslash escapes such as `\\u{0000}`, stays unchanged.

const CONTEXT_LINES: usize = 3;
const MAX_DIFF_BYTES: usize = 16 * 1024;
const MAX_DISPLAY_LINES: usize = 100;
const MAX_LINE_BYTES: usize = 512;
const MAX_EDIT_DISTANCE: usize = 128;
const MAX_SNAKE_COMPARISONS: usize = 1_000_000;
const TRUNCATION_MARKER: &str = "... [preview truncated; remaining diff lines omitted]\n";

#[derive(Clone, Copy)]
enum Op<'a> {
    Equal(&'a str),
    Delete(&'a str),
    Insert(&'a str),
}

impl Op<'_> {
    fn consumes_old(self) -> bool {
        matches!(self, Self::Equal(_) | Self::Delete(_))
    }

    fn consumes_new(self) -> bool {
        matches!(self, Self::Equal(_) | Self::Insert(_))
    }

    fn changed(self) -> bool {
        !matches!(self, Self::Equal(_))
    }
}

/// Build a bounded unified diff. The fallback still describes a valid
/// transformation, but may collapse distant changes into one larger hunk.
pub(super) fn unified_diff(path: &str, original: Option<&str>, replacement: &str) -> String {
    let old_lines = original.map(lines).unwrap_or_default();
    let new_lines = lines(replacement);
    let ops = bounded_myers(&old_lines, &new_lines)
        .unwrap_or_else(|| coarse_diff(&old_lines, &new_lines));

    let old_path = original
        .map(|_| format!("a/{}", safe_path(path)))
        .unwrap_or_else(|| "/dev/null".to_owned());
    let new_path = format!("b/{}", safe_path(path));
    let mut output = format!("--- {old_path}\n+++ {new_path}\n");
    let mut display_lines = 2;
    let hunks = hunk_ranges(&ops);
    for (start, end) in hunks {
        let old_before = ops[..start].iter().filter(|op| op.consumes_old()).count();
        let new_before = ops[..start].iter().filter(|op| op.consumes_new()).count();
        let old_count = ops[start..end]
            .iter()
            .filter(|op| op.consumes_old())
            .count();
        let new_count = ops[start..end]
            .iter()
            .filter(|op| op.consumes_new())
            .count();
        let old_start = if old_count == 0 {
            old_before
        } else {
            old_before + 1
        };
        let new_start = if new_count == 0 {
            new_before
        } else {
            new_before + 1
        };
        let header = format!("@@ -{old_start},{old_count} +{new_start},{new_count} @@\n");
        if !append_bounded(&mut output, &header, &mut display_lines) {
            break;
        }
        let mut truncated = false;
        for op in &ops[start..end] {
            if !append_op(&mut output, *op, &mut display_lines) {
                truncated = true;
                break;
            }
        }
        if truncated {
            break;
        }
    }
    output
}

fn lines(value: &str) -> Vec<&str> {
    value.split_inclusive('\n').collect()
}

fn bounded_myers<'a>(old: &[&'a str], new: &[&'a str]) -> Option<Vec<Op<'a>>> {
    let max_distance = old.len().saturating_add(new.len()).min(MAX_EDIT_DISTANCE);
    let offset = max_distance as isize + 1;
    let mut frontier = vec![-1isize; max_distance * 2 + 3];
    frontier[(offset + 1) as usize] = 0;
    let mut trace = Vec::with_capacity(max_distance + 1);
    let mut comparisons = 0usize;

    for distance in 0..=max_distance {
        trace.push(frontier.clone());
        for diagonal in (-(distance as isize)..=distance as isize).step_by(2) {
            let slot = (offset + diagonal) as usize;
            let mut x = if diagonal == -(distance as isize)
                || (diagonal != distance as isize && frontier[slot - 1] < frontier[slot + 1])
            {
                frontier[slot + 1]
            } else {
                frontier[slot - 1] + 1
            };
            let mut y = x - diagonal;
            while x >= 0
                && y >= 0
                && (x as usize) < old.len()
                && (y as usize) < new.len()
                && old[x as usize] == new[y as usize]
            {
                comparisons += 1;
                if comparisons > MAX_SNAKE_COMPARISONS {
                    return None;
                }
                x += 1;
                y += 1;
            }
            frontier[slot] = x;
            if x as usize >= old.len() && y as usize >= new.len() {
                return Some(backtrack(&trace, distance, old, new, offset));
            }
        }
    }
    None
}

fn backtrack<'a>(
    trace: &[Vec<isize>],
    distance: usize,
    old: &[&'a str],
    new: &[&'a str],
    offset: isize,
) -> Vec<Op<'a>> {
    let mut reversed = Vec::with_capacity(old.len() + new.len());
    let (mut x, mut y) = (old.len() as isize, new.len() as isize);
    for current_distance in (0..=distance).rev() {
        let frontier = &trace[current_distance];
        let diagonal = x - y;
        let slot = (offset + diagonal) as usize;
        let previous_diagonal = if diagonal == -(current_distance as isize)
            || (diagonal != current_distance as isize && frontier[slot - 1] < frontier[slot + 1])
        {
            diagonal + 1
        } else {
            diagonal - 1
        };
        let previous_x = frontier[(offset + previous_diagonal) as usize];
        let previous_y = previous_x - previous_diagonal;
        while x > previous_x && y > previous_y {
            reversed.push(Op::Equal(old[(x - 1) as usize]));
            x -= 1;
            y -= 1;
        }
        if current_distance > 0 {
            if x == previous_x {
                reversed.push(Op::Insert(new[(y - 1) as usize]));
                y -= 1;
            } else {
                reversed.push(Op::Delete(old[(x - 1) as usize]));
                x -= 1;
            }
        }
    }
    while x > 0 && y > 0 {
        reversed.push(Op::Equal(old[(x - 1) as usize]));
        x -= 1;
        y -= 1;
    }
    while x > 0 {
        reversed.push(Op::Delete(old[(x - 1) as usize]));
        x -= 1;
    }
    while y > 0 {
        reversed.push(Op::Insert(new[(y - 1) as usize]));
        y -= 1;
    }
    reversed.reverse();
    reversed
}

fn coarse_diff<'a>(old: &[&'a str], new: &[&'a str]) -> Vec<Op<'a>> {
    let prefix = old
        .iter()
        .zip(new)
        .take_while(|(left, right)| left == right)
        .count();
    let suffix = old[prefix..]
        .iter()
        .rev()
        .zip(new[prefix..].iter().rev())
        .take_while(|(left, right)| left == right)
        .count();
    let mut ops = Vec::with_capacity(old.len() + new.len());
    ops.extend(old[..prefix].iter().copied().map(Op::Equal));
    ops.extend(
        old[prefix..old.len() - suffix]
            .iter()
            .copied()
            .map(Op::Delete),
    );
    ops.extend(
        new[prefix..new.len() - suffix]
            .iter()
            .copied()
            .map(Op::Insert),
    );
    if suffix > 0 {
        ops.extend(old[old.len() - suffix..].iter().copied().map(Op::Equal));
    }
    ops
}

fn hunk_ranges(ops: &[Op<'_>]) -> Vec<(usize, usize)> {
    let mut hunks: Vec<(usize, usize)> = Vec::new();
    for (index, _) in ops.iter().enumerate().filter(|(_, op)| op.changed()) {
        let start = index.saturating_sub(CONTEXT_LINES);
        let end = (index + CONTEXT_LINES + 1).min(ops.len());
        if let Some((_, previous_end)) = hunks.last_mut()
            && start <= *previous_end
        {
            *previous_end = (*previous_end).max(end);
        } else {
            hunks.push((start, end));
        }
    }
    hunks
}

fn append_op(output: &mut String, op: Op<'_>, display_lines: &mut usize) -> bool {
    let (marker, line) = match op {
        Op::Equal(line) => (' ', line),
        Op::Delete(line) => ('-', line),
        Op::Insert(line) => ('+', line),
    };
    let terminated = line.ends_with('\n');
    let content = line.strip_suffix('\n').unwrap_or(line);
    let rendered = bounded_line(marker, content);
    if !append_bounded(output, &rendered, display_lines) {
        return false;
    }
    if !terminated && !append_bounded(output, "\\ No newline at end of file\n", display_lines) {
        return false;
    }
    true
}

fn bounded_line(marker: char, line: &str) -> String {
    const LINE_TRUNCATION: &str = "… [line truncated]";
    let content_limit = MAX_LINE_BYTES.saturating_sub(2);
    let mut visible = String::new();
    let mut checkpoints = Vec::new();
    let mut truncated = false;
    for character in line.chars() {
        let part = visible_character(character);
        if visible.len() + part.len() > content_limit {
            truncated = true;
            break;
        }
        visible.push_str(&part);
        checkpoints.push(visible.len());
    }
    if truncated {
        let visible_limit = content_limit.saturating_sub(LINE_TRUNCATION.len());
        while visible.len() > visible_limit {
            visible.truncate(checkpoints.pop().unwrap_or(0));
        }
        visible.push_str(LINE_TRUNCATION);
    }

    let mut result = String::new();
    result.push(marker);
    result.push_str(&visible);
    result.push('\n');
    result
}

fn visible_character(character: char) -> String {
    let code = character as u32;
    if code <= 0x1f {
        return char::from_u32(0x2400 + code).unwrap().to_string();
    }
    if code == 0x7f {
        return "␡".to_owned();
    }
    if (0x80..=0x9f).contains(&code) {
        return visible_control_label(code, c1_name(code));
    }
    if let Some(name) = invisible_format_name(code) {
        return visible_control_label(code, name);
    }
    match code {
        0x00a0 => visible_control_label(code, "NBSP"),
        0x1680 => visible_control_label(code, "OGHAM SPACE MARK"),
        0x2000 => visible_control_label(code, "EN QUAD"),
        0x2001 => visible_control_label(code, "EM QUAD"),
        0x2002 => visible_control_label(code, "EN SPACE"),
        0x2003 => visible_control_label(code, "EM SPACE"),
        0x2004 => visible_control_label(code, "THREE-PER-EM SPACE"),
        0x2005 => visible_control_label(code, "FOUR-PER-EM SPACE"),
        0x2006 => visible_control_label(code, "SIX-PER-EM SPACE"),
        0x2007 => visible_control_label(code, "FIGURE SPACE"),
        0x2008 => visible_control_label(code, "PUNCTUATION SPACE"),
        0x2009 => visible_control_label(code, "THIN SPACE"),
        0x200a => visible_control_label(code, "HAIR SPACE"),
        0x2028 => visible_control_label(code, "LINE SEPARATOR"),
        0x2029 => visible_control_label(code, "PARAGRAPH SEPARATOR"),
        0x202f => visible_control_label(code, "NNBSP"),
        0x205f => visible_control_label(code, "MEDIUM MATHEMATICAL SPACE"),
        0x3000 => visible_control_label(code, "IDEOGRAPHIC SPACE"),
        _ => character.to_string(),
    }
}

fn visible_control_label(code: u32, name: &str) -> String {
    format!("⟦U+{code:04X} {name}⟧")
}

fn c1_name(code: u32) -> &'static str {
    match code {
        0x80 => "PAD",
        0x81 => "HOP",
        0x82 => "BPH",
        0x83 => "NBH",
        0x84 => "IND",
        0x85 => "NEL",
        0x86 => "SSA",
        0x87 => "ESA",
        0x88 => "HTS",
        0x89 => "HTJ",
        0x8a => "VTS",
        0x8b => "PLD",
        0x8c => "PLU",
        0x8d => "RI",
        0x8e => "SS2",
        0x8f => "SS3",
        0x90 => "DCS",
        0x91 => "PU1",
        0x92 => "PU2",
        0x93 => "STS",
        0x94 => "CCH",
        0x95 => "MW",
        0x96 => "SPA",
        0x97 => "EPA",
        0x98 => "SOS",
        0x99 => "SGCI",
        0x9a => "SCI",
        0x9b => "CSI",
        0x9c => "ST",
        0x9d => "OSC",
        0x9e => "PM",
        0x9f => "APC",
        _ => "C1 CONTROL",
    }
}

fn invisible_format_name(code: u32) -> Option<&'static str> {
    Some(match code {
        0x00ad => "SOFT HYPHEN",
        0x034f => "CGJ",
        0x061c => "ALM",
        0x180e => "MVS",
        0x200b => "ZWSP",
        0x200c => "ZWNJ",
        0x200d => "ZWJ",
        0x200e => "LRM",
        0x200f => "RLM",
        0x202a => "LRE",
        0x202b => "RLE",
        0x202c => "PDF",
        0x202d => "LRO",
        0x202e => "RLO",
        0x2060 => "WORD JOINER",
        0x2061 => "FUNCTION APPLICATION",
        0x2062 => "INVISIBLE TIMES",
        0x2063 => "INVISIBLE SEPARATOR",
        0x2064 => "INVISIBLE PLUS",
        0x2066 => "LRI",
        0x2067 => "RLI",
        0x2068 => "FSI",
        0x2069 => "PDI",
        0x206a => "ISS",
        0x206b => "ASS",
        0x206c => "IAFS",
        0x206d => "AASS",
        0x206e => "NADS",
        0x206f => "NODS",
        0xfe0e => "VS15",
        0xfe0f => "VS16",
        0xfeff => "BOM",
        0xfff9 => "INTERLINEAR ANNOTATION ANCHOR",
        0xfffa => "INTERLINEAR ANNOTATION SEPARATOR",
        0xfffb => "INTERLINEAR ANNOTATION TERMINATOR",
        _ => return None,
    })
}

fn append_bounded(output: &mut String, text: &str, display_lines: &mut usize) -> bool {
    let added_lines = text.bytes().filter(|byte| *byte == b'\n').count();
    if output.len() + text.len() + TRUNCATION_MARKER.len() <= MAX_DIFF_BYTES
        && *display_lines + added_lines < MAX_DISPLAY_LINES
    {
        output.push_str(text);
        *display_lines += added_lines;
        true
    } else {
        output.push_str(TRUNCATION_MARKER);
        false
    }
}

fn safe_path(path: &str) -> String {
    const MAX_PATH_BYTES: usize = 1024;
    let escaped: String = path
        .chars()
        .map(|character| {
            if character.is_control() {
                format!("\\u{{{:x}}}", character as u32)
            } else {
                visible_character(character)
            }
        })
        .collect();
    if escaped.len() <= MAX_PATH_BYTES {
        return escaped;
    }
    let mut end = MAX_PATH_BYTES - "… [path truncated]".len();
    while !escaped.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}… [path truncated]", &escaped[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn emits_separate_hunks_with_real_line_numbers_and_context() {
        let old = "one\ntwo\nthree\nfour\nfive\nsix\nseven\neight\nnine\nten\neleven\ntwelve\nthirteen\nfourteen\n";
        let new = "one\ntwo changed\nthree\nfour\nfive\nsix\nseven\neight\nnine\nten\neleven\ntwelve changed\nthirteen\nfourteen\n";
        let diff = unified_diff("src/file.rs", Some(old), new);
        assert!(diff.contains("--- a/src/file.rs\n+++ b/src/file.rs\n"));
        assert!(diff.contains("@@ -1,5 +1,5 @@"));
        assert!(diff.contains("@@ -9,6 +9,6 @@"));
        assert!(diff.contains("-two\n+two changed\n"));
        assert!(diff.contains("-twelve\n+twelve changed\n"));
    }

    #[test]
    fn marks_new_file_and_preserves_utf8_while_truncating_long_lines() {
        let content = format!("{}\n", "界".repeat(300));
        let diff = unified_diff("new.txt", None, &content);
        assert!(diff.starts_with("--- /dev/null\n+++ b/new.txt\n@@ -0,0 +1,1 @@\n"));
        assert!(diff.contains("界"));
        assert!(diff.contains("… [line truncated]"));
        assert!(diff.is_char_boundary(diff.len()));
        assert!(diff.len() < 1024);
        assert!(bounded_line('+', &"界".repeat(300)).len() <= MAX_LINE_BYTES);
    }

    #[test]
    fn renders_controls_and_invisible_spacing_without_confusing_literal_escapes() {
        let old = "value=\\u{0000}\r\n\tline\u{001b}[31m\u{202e}x\n";
        let new = "value=\0\r\n line\u{009b}31m\u{2067}x\n";
        let diff = unified_diff("controls.rs", Some(old), new);

        assert!(diff.contains(r"-value=\u{0000}␍"));
        assert!(diff.contains("+value=␀␍"));
        assert!(diff.contains("-␉line␛[31m⟦U+202E RLO⟧x"));
        assert!(diff.contains("+ line⟦U+009B CSI⟧31m⟦U+2067 RLI⟧x"));
        assert!(
            diff.chars()
                .all(|character| !character.is_control() || character == '\n')
        );
        assert!(!diff.contains('\u{202e}') && !diff.contains('\u{2067}'));
    }

    #[test]
    fn expanded_control_rendering_still_respects_line_and_diff_caps() {
        let content = format!("{}\n", "\0\u{009b}\u{202e}".repeat(500));
        let rendered = bounded_line('+', content.trim_end_matches('\n'));
        let diff = unified_diff("controls.rs", None, &content);
        assert!(rendered.len() <= MAX_LINE_BYTES);
        assert!(diff.len() <= MAX_DIFF_BYTES);
        assert!(diff.lines().count() <= MAX_DISPLAY_LINES);
        assert!(rendered.contains("… [line truncated]"));
        assert!(
            diff.contains("... [preview truncated; remaining diff lines omitted]")
                || diff.contains("… [line truncated]")
        );
        assert!(
            diff.chars()
                .all(|character| !character.is_control() || character == '\n')
        );
    }

    #[test]
    fn caps_large_previews_with_an_explicit_truncation_marker() {
        let content = (0..20_000)
            .map(|index| format!("line {index}\n"))
            .collect::<String>();
        let diff = unified_diff("large.txt", None, &content);
        assert!(diff.ends_with(TRUNCATION_MARKER));
        assert!(diff.len() <= MAX_DIFF_BYTES);
        assert!(diff.lines().count() <= MAX_DISPLAY_LINES);
    }

    #[test]
    fn bounded_myers_replays_all_small_line_sequences() {
        const ALPHABET: [&str; 5] = ["", "\n", "a\n", "b\n", "a"];
        let mut sequences = vec![Vec::<&str>::new()];
        for length in 1..=3 {
            let count = ALPHABET.len().pow(length as u32);
            for mut encoded in 0..count {
                let mut sequence = Vec::with_capacity(length);
                for _ in 0..length {
                    sequence.push(ALPHABET[encoded % ALPHABET.len()]);
                    encoded /= ALPHABET.len();
                }
                sequences.push(sequence);
            }
        }

        for old in &sequences {
            for new in &sequences {
                let ops = bounded_myers(old, new).expect("small diff stays within budget");
                let (mut old_index, mut new_index) = (0, 0);
                for op in ops {
                    match op {
                        Op::Equal(line) => {
                            assert_eq!(old.get(old_index), Some(&line));
                            assert_eq!(new.get(new_index), Some(&line));
                            old_index += 1;
                            new_index += 1;
                        }
                        Op::Delete(line) => {
                            assert_eq!(old.get(old_index), Some(&line));
                            old_index += 1;
                        }
                        Op::Insert(line) => {
                            assert_eq!(new.get(new_index), Some(&line));
                            new_index += 1;
                        }
                    }
                }
                assert_eq!(old_index, old.len());
                assert_eq!(new_index, new.len());
            }
        }
    }

    #[test]
    fn context_ranges_merge_at_six_lines_and_split_after_that() {
        let mut ops = vec![Op::Equal("line\n"); 14];
        ops[1] = Op::Delete("old\n");
        ops[2] = Op::Insert("new\n");
        ops[10] = Op::Delete("old\n");
        ops[11] = Op::Insert("new\n");
        assert_eq!(hunk_ranges(&ops).len(), 2);

        ops[10] = Op::Equal("line\n");
        ops[11] = Op::Equal("line\n");
        ops[9] = Op::Delete("old\n");
        ops[10] = Op::Insert("new\n");
        assert_eq!(hunk_ranges(&ops).len(), 1);
    }

    #[test]
    fn unchanged_and_newline_only_inputs_have_consistent_diff_headers() {
        assert_eq!(
            unified_diff("same", Some(""), ""),
            "--- a/same\n+++ b/same\n"
        );
        assert_eq!(
            unified_diff("same", Some("same\n"), "same\n"),
            "--- a/same\n+++ b/same\n"
        );
        assert!(unified_diff("newline", None, "\n").contains("@@ -0,0 +1,1 @@"));
        assert!(unified_diff("empty", None, "").contains("--- /dev/null\n+++ b/empty\n"));
    }

    #[test]
    fn path_escaping_preserves_printable_unicode_and_escapes_controls() {
        assert_eq!(safe_path("src/café.rs\nnew"), "src/café.rs\\u{a}new");
        assert!(safe_path("src/a\u{202e}b.rs").contains("U+202E"));
    }
}
