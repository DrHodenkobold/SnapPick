//! A small Markdown subset turned into positioned draw commands, so the answer window can show
//! headings, bold/italic, inline code, code blocks, lists, quotes and rules without a web view.
//! Pure logic: text is measured through the `Measure` trait, so it is testable without GDI.

pub const F_REG: usize = 0;
pub const F_BOLD: usize = 1;
pub const F_ITAL: usize = 2;
pub const F_BOLDITAL: usize = 3;
pub const F_CODE: usize = 4;
pub const F_H1: usize = 5; // F_H1..F_H1+2 are heading levels 1..3

pub trait Measure {
    fn width(&mut self, font: usize, s: &[u16]) -> i32;
    fn height(&mut self, font: usize) -> i32;
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum RectKind {
    Code,
    Bar,
    Rule,
}

#[derive(Clone, Debug)]
pub enum Cmd {
    Text { x: i32, y: i32, s: Vec<u16>, font: usize },
    Rect { x: i32, y: i32, w: i32, h: i32, kind: RectKind },
}

pub struct Layout {
    pub cmds: Vec<Cmd>,
    pub height: i32,
}

#[derive(Clone, Debug, PartialEq)]
enum Block {
    Heading(usize, String),
    Para(String),
    Bullet { depth: usize, marker: String, text: String },
    Quote(String),
    Code(Vec<String>),
    Rule,
    /// Blank line in plain (non-Markdown) mode.
    Gap,
}

#[derive(Clone, Debug, PartialEq)]
struct Run {
    text: String,
    bold: bool,
    italic: bool,
    code: bool,
}

// ---------------------------------------------------------------- parsing

fn parse(text: &str) -> Vec<Block> {
    let mut blocks: Vec<Block> = Vec::new();
    let mut para = String::new();
    let mut code: Vec<String> = Vec::new();
    let mut table: Vec<String> = Vec::new();
    let mut in_code = false;

    fn flush(blocks: &mut Vec<Block>, para: &mut String, table: &mut Vec<String>) {
        if !para.is_empty() {
            blocks.push(Block::Para(std::mem::take(para)));
        }
        if !table.is_empty() {
            blocks.push(Block::Code(std::mem::take(table)));
        }
    }

    for raw in text.replace("\r\n", "\n").lines() {
        let line = raw.trim_end();
        if in_code {
            if line.trim_start().starts_with("```") {
                blocks.push(Block::Code(std::mem::take(&mut code)));
                in_code = false;
            } else {
                code.push(raw.to_string());
            }
            continue;
        }
        let t = line.trim_start();
        let indent = line.len() - t.len();
        if t.starts_with("```") {
            flush(&mut blocks, &mut para, &mut table);
            in_code = true;
            continue;
        }
        if t.is_empty() {
            flush(&mut blocks, &mut para, &mut table);
            continue;
        }
        if t.starts_with('|') {
            if !para.is_empty() {
                blocks.push(Block::Para(std::mem::take(&mut para)));
            }
            table.push(t.to_string());
            continue;
        }
        if !table.is_empty() {
            blocks.push(Block::Code(std::mem::take(&mut table)));
        }

        let hashes = t.chars().take_while(|&c| c == '#').count();
        let is_heading = (1..=6).contains(&hashes) && t[hashes..].starts_with(' ');
        let is_rule = t.len() >= 3 && t.chars().all(|c| matches!(c, '-' | '*' | '_' | ' ')) && t.chars().filter(|c| *c != ' ').count() >= 3;
        let bullet = ["- ", "* ", "+ "].iter().find_map(|p| t.strip_prefix(p));
        let num = numbered(t);
        // Only a new block ends the running paragraph; a plain line just continues it.
        if (is_heading || is_rule || t.starts_with('>') || bullet.is_some() || num.is_some()) && !para.is_empty() {
            blocks.push(Block::Para(std::mem::take(&mut para)));
        }
        if is_heading {
            blocks.push(Block::Heading(hashes.min(3), t[hashes..].trim().to_string()));
        } else if is_rule {
            blocks.push(Block::Rule);
        } else if let Some(rest) = t.strip_prefix('>') {
            let rest = rest.trim().to_string();
            match blocks.last_mut() {
                Some(Block::Quote(q)) => {
                    q.push(' ');
                    q.push_str(&rest);
                }
                _ => blocks.push(Block::Quote(rest)),
            }
        } else if let Some(rest) = bullet {
            blocks.push(Block::Bullet { depth: indent / 2, marker: "•".into(), text: rest.trim().to_string() });
        } else if let Some((marker, rest)) = num {
            blocks.push(Block::Bullet { depth: indent / 2, marker, text: rest.trim().to_string() });
        } else {
            if !para.is_empty() {
                para.push(' ');
            }
            para.push_str(t);
        }
    }
    if in_code && !code.is_empty() {
        blocks.push(Block::Code(code)); // unterminated fence
    }
    flush(&mut blocks, &mut para, &mut table);
    blocks
}

fn numbered(t: &str) -> Option<(String, &str)> {
    let digits = t.chars().take_while(|c| c.is_ascii_digit()).count();
    if digits == 0 || digits > 3 {
        return None;
    }
    let rest = &t[digits..];
    let rest = rest.strip_prefix(". ").or_else(|| rest.strip_prefix(") "))?;
    Some((format!("{}.", &t[..digits]), rest))
}

fn plain_blocks(text: &str) -> Vec<Block> {
    text.replace("\r\n", "\n")
        .lines()
        .map(|l| if l.trim().is_empty() { Block::Gap } else { Block::Para(l.trim_end().to_string()) })
        .collect()
}

fn inline(s: &str) -> Vec<Run> {
    let chars: Vec<char> = s.chars().collect();
    let mut runs: Vec<Run> = Vec::new();
    let (mut bold, mut italic) = (false, false);
    let mut ital_ch = '*';
    let mut cur = String::new();
    let mut i = 0;

    macro_rules! flush {
        () => {
            if !cur.is_empty() {
                runs.push(Run { text: std::mem::take(&mut cur), bold, italic, code: false });
            }
        };
    }
    let rest_has = |from: usize, pat: &[char]| -> bool { chars[from..].windows(pat.len()).any(|w| w == pat) };

    while i < chars.len() {
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        match c {
            '\\' if next.map_or(false, |n| n.is_ascii_punctuation()) => {
                cur.push(next.unwrap());
                i += 2;
            }
            '`' => {
                if let Some(off) = chars[i + 1..].iter().position(|&x| x == '`') {
                    flush!();
                    let inner: String = chars[i + 1..i + 1 + off].iter().collect();
                    runs.push(Run { text: inner, bold: false, italic: false, code: true });
                    i += off + 2;
                } else {
                    cur.push('`');
                    i += 1;
                }
            }
            '*' | '_' => {
                let double = next == Some(c);
                let prev_alnum = i > 0 && chars[i - 1].is_alphanumeric();
                if double && (bold || rest_has(i + 2, &[c, c])) && !(c == '_' && prev_alnum && !bold) {
                    flush!();
                    bold = !bold;
                    i += 2;
                } else if !double && italic && c == ital_ch && !next.map_or(false, |n| c == '_' && n.is_alphanumeric()) {
                    flush!();
                    italic = false;
                    i += 1;
                } else if !double
                    && !italic
                    && next.map_or(false, |n| !n.is_whitespace())
                    && !(c == '_' && prev_alnum)
                    && rest_has(i + 1, &[c])
                {
                    flush!();
                    italic = true;
                    ital_ch = c;
                    i += 1;
                } else {
                    let n = if double { 2 } else { 1 };
                    for _ in 0..n {
                        cur.push(c);
                    }
                    i += n;
                }
            }
            '[' => {
                // [text](url) -> just the text
                if let Some(close) = chars[i + 1..].iter().position(|&x| x == ']') {
                    let after = i + 1 + close + 1;
                    if chars.get(after) == Some(&'(') {
                        if let Some(end) = chars[after + 1..].iter().position(|&x| x == ')') {
                            cur.extend(&chars[i + 1..i + 1 + close]);
                            i = after + 1 + end + 1;
                            continue;
                        }
                    }
                }
                cur.push('[');
                i += 1;
            }
            _ => {
                cur.push(c);
                i += 1;
            }
        }
    }
    flush!();
    runs
}

// ---------------------------------------------------------------- layout

struct Token {
    text: Vec<u16>,
    font: usize,
    space: bool,
    w: i32,
}

struct Flow<'a, M: Measure> {
    m: &'a mut M,
    cmds: Vec<Cmd>,
    y: i32,
    max_h: i32,
    truncated: bool,
    last_end: Option<(i32, i32, usize)>,
    line_gap: i32,
}

impl<M: Measure> Flow<'_, M> {
    /// Emit one finished line; false when it doesn't fit under `max_h` (and everything after is dropped).
    fn emit_line(&mut self, x0: i32, items: &[Token], line_h: i32) -> bool {
        if self.truncated {
            return false;
        }
        if self.y > 0 && self.y + line_h > self.max_h {
            self.truncated = true;
            return false;
        }
        let mut items: Vec<&Token> = items.iter().collect();
        while items.last().map_or(false, |t| t.space) {
            items.pop();
        }
        let mut x = x0;
        let mut run: Option<(i32, usize, Vec<u16>)> = None;
        for t in items {
            match &mut run {
                Some((_, f, s)) if *f == t.font => s.extend(&t.text),
                _ => {
                    if let Some((rx, f, s)) = run.take() {
                        self.cmds.push(Cmd::Text { x: rx, y: self.y, s, font: f });
                    }
                    run = Some((x, t.font, t.text.clone()));
                }
            }
            x += t.w;
            self.last_end = Some((x, self.y, t.font));
        }
        if let Some((rx, f, s)) = run {
            self.cmds.push(Cmd::Text { x: rx, y: self.y, s, font: f });
        }
        self.y += line_h + self.line_gap;
        true
    }

    /// Word-wrap `runs` (text, font) into `avail` pixels starting at x = `x0`.
    fn flow(&mut self, x0: i32, avail: i32, runs: &[(String, usize)]) {
        let mut tokens: Vec<Token> = Vec::new();
        for (text, font) in runs {
            let mut word = String::new();
            let mut push = |this: &mut Self, s: &str, space: bool| {
                if s.is_empty() {
                    return;
                }
                let u: Vec<u16> = s.encode_utf16().collect();
                let w = this.m.width(*font, &u);
                tokens.push(Token { text: u, font: *font, space, w });
            };
            for ch in text.chars() {
                if ch == ' ' {
                    push(self, &std::mem::take(&mut word), false);
                    push(self, " ", true);
                } else {
                    word.push(ch);
                }
            }
            push(self, &word, false);
        }

        let mut line: Vec<Token> = Vec::new();
        let (mut cur_w, mut line_h) = (0, 0);
        for t in tokens {
            if t.space && line.is_empty() {
                continue;
            }
            if !t.space && !line.is_empty() && cur_w + t.w > avail {
                if !self.emit_line(x0, &line, line_h) {
                    return;
                }
                line.clear();
                cur_w = 0;
                line_h = 0;
            }
            line_h = line_h.max(self.m.height(t.font));
            cur_w += t.w;
            line.push(t);
        }
        if !line.is_empty() {
            self.emit_line(x0, &line, line_h);
        }
    }
}

/// Lay `text` out in `width` pixels; stops (with an ellipsis) once `max_h` would be exceeded.
/// `markdown == false` keeps the text plain: one paragraph per source line, no styling.
/// `scale100` is the DPI scale in percent (100 = 96 dpi), used for the fixed paddings.
pub fn layout<M: Measure>(text: &str, markdown: bool, width: i32, max_h: i32, m: &mut M, scale100: i32) -> Layout {
    let px = |v: i32| (v * scale100 / 100).max(1);
    let base_h = m.height(F_REG);
    let blocks = if markdown { parse(text) } else { plain_blocks(text) };
    let mut f = Flow { m, cmds: Vec::new(), y: 0, max_h, truncated: false, last_end: None, line_gap: px(2) };
    let block_gap = (base_h * 35 / 100).max(px(3));

    for (i, b) in blocks.iter().enumerate() {
        if f.truncated {
            break;
        }
        if i > 0 {
            f.y += match b {
                Block::Gap => 0,
                Block::Heading(..) => block_gap + block_gap / 2,
                _ => block_gap,
            };
            if matches!(blocks[i - 1], Block::Gap) {
                f.y += 0;
            }
        }
        let start_y = f.y;
        match b {
            Block::Gap => f.y += base_h / 2,
            Block::Heading(n, t) => f.flow(0, width, &[(t.clone(), F_H1 + n - 1)]),
            Block::Para(t) => {
                let runs = if markdown { styled(t) } else { vec![(t.clone(), F_REG)] };
                f.flow(0, width, &runs)
            }
            Block::Bullet { depth, marker, text } => {
                let indent = *depth as i32 * px(14);
                let mw = f.m.width(F_REG, &marker.encode_utf16().collect::<Vec<_>>());
                let text_x = indent + mw.max(px(9)) + px(6);
                let (y0, n0) = (f.y, f.cmds.len());
                f.flow(text_x, width - text_x, &styled(text));
                if f.cmds.len() > n0 {
                    f.cmds.push(Cmd::Text { x: indent, y: y0, s: marker.encode_utf16().collect(), font: F_REG });
                }
            }
            Block::Quote(t) => {
                let ind = px(12);
                f.flow(ind, width - ind, &styled(t));
                let h = f.y - start_y - f.line_gap;
                if h > 0 {
                    f.cmds.push(Cmd::Rect { x: 0, y: start_y, w: px(3), h, kind: RectKind::Bar });
                }
            }
            Block::Code(lines) => {
                let pad = px(5);
                let ch = f.m.height(F_CODE);
                let inner = width - 2 * pad;
                f.y += pad;
                let top = start_y;
                let mut rows: Vec<String> = Vec::new();
                for l in lines {
                    rows.extend(wrap_chars(f.m, l, inner));
                }
                for r in rows {
                    if f.y + ch > f.max_h && f.y > 0 {
                        f.truncated = true;
                        break;
                    }
                    f.cmds.push(Cmd::Text { x: pad, y: f.y, s: r.encode_utf16().collect(), font: F_CODE });
                    f.last_end = Some((pad + 0, f.y, F_CODE));
                    f.y += ch;
                }
                f.y += pad;
                let h = f.y - top;
                f.cmds.insert(0, Cmd::Rect { x: 0, y: top, w: width, h, kind: RectKind::Code });
            }
            Block::Rule => {
                f.y += px(3);
                f.cmds.push(Cmd::Rect { x: 0, y: f.y, w: width, h: px(1), kind: RectKind::Rule });
                f.y += px(4);
            }
        }
    }

    let mut height = (f.y - f.line_gap).max(base_h);
    if f.truncated {
        let ell: Vec<u16> = "…".encode_utf16().collect();
        let w = f.m.width(F_REG, &ell);
        let (x, y, _) = f.last_end.unwrap_or((0, 0, F_REG));
        f.cmds.push(Cmd::Text { x: (x + px(2)).min((width - w).max(0)), y, s: ell, font: F_REG });
        height = height.min(max_h.max(base_h));
    }
    Layout { cmds: f.cmds, height }
}

fn styled(t: &str) -> Vec<(String, usize)> {
    inline(t)
        .into_iter()
        .map(|r| {
            let font = if r.code {
                F_CODE
            } else {
                match (r.bold, r.italic) {
                    (false, false) => F_REG,
                    (true, false) => F_BOLD,
                    (false, true) => F_ITAL,
                    (true, true) => F_BOLDITAL,
                }
            };
            (r.text, font)
        })
        .collect()
}

/// Break a code line into rows no wider than `avail`, splitting between characters.
fn wrap_chars<M: Measure>(m: &mut M, line: &str, avail: i32) -> Vec<String> {
    let line = line.replace('\t', "    ");
    let mut rows = Vec::new();
    let mut cur = String::new();
    let mut cur_w = 0;
    for ch in line.chars() {
        let mut buf = [0u16; 2];
        let w = m.width(F_CODE, ch.encode_utf16(&mut buf));
        if cur_w + w > avail && !cur.is_empty() {
            rows.push(std::mem::take(&mut cur));
            cur_w = 0;
        }
        cur.push(ch);
        cur_w += w;
    }
    rows.push(cur);
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 8 px per char, 16 px lines (headings 20), code the same width.
    struct Fake;
    impl Measure for Fake {
        fn width(&mut self, _f: usize, s: &[u16]) -> i32 {
            s.len() as i32 * 8
        }
        fn height(&mut self, f: usize) -> i32 {
            if f >= F_H1 { 20 } else { 16 }
        }
    }

    fn texts(l: &Layout) -> Vec<String> {
        l.cmds.iter().filter_map(|c| match c {
            Cmd::Text { s, .. } => Some(String::from_utf16_lossy(s)),
            _ => None,
        }).collect()
    }

    #[test]
    fn inline_styles() {
        let r = inline("a **bold** and *it* and `code` [link](http://x) snake_case");
        assert!(r.iter().any(|r| r.text == "bold" && r.bold));
        assert!(r.iter().any(|r| r.text == "it" && r.italic));
        assert!(r.iter().any(|r| r.text == "code" && r.code));
        let joined: String = r.iter().map(|r| r.text.as_str()).collect();
        assert!(joined.contains("link") && !joined.contains("http"));
        assert!(joined.contains("snake_case"), "underscores inside words stay literal: {joined}");
    }

    #[test]
    fn lone_markers_stay_literal() {
        let r = inline("2 * 3 = 6 and **unclosed");
        let joined: String = r.iter().map(|r| r.text.as_str()).collect();
        assert_eq!(joined, "2 * 3 = 6 and **unclosed");
    }

    #[test]
    fn blocks() {
        let b = parse("# Title\n\nSome text\nmore text\n\n- one\n- two\n1. first\n> quote\n---\n```\ncode line\n```\n| a | b |\n|---|---|");
        assert_eq!(b[0], Block::Heading(1, "Title".into()));
        assert_eq!(b[1], Block::Para("Some text more text".into()));
        assert!(matches!(&b[2], Block::Bullet { marker, .. } if marker == "•"));
        assert!(matches!(&b[4], Block::Bullet { marker, .. } if marker == "1."));
        assert_eq!(b[5], Block::Quote("quote".into()));
        assert_eq!(b[6], Block::Rule);
        assert_eq!(b[7], Block::Code(vec!["code line".into()]));
        assert!(matches!(&b[8], Block::Code(rows) if rows.len() == 2));
    }

    #[test]
    fn wraps_and_stays_in_width() {
        let l = layout("aaaa bbbb cccc dddd", true, 80, 1000, &mut Fake, 100); // 10 chars per line
        assert_eq!(texts(&l), vec!["aaaa bbbb", "cccc dddd"]);
        for c in &l.cmds {
            if let Cmd::Text { x, s, .. } = c {
                assert!(*x + s.len() as i32 * 8 <= 80);
            }
        }
    }

    #[test]
    fn truncates_with_ellipsis() {
        let l = layout("one two three four five six seven eight nine ten", true, 64, 40, &mut Fake, 100);
        assert!(texts(&l).last().unwrap().contains('…'));
        assert!(l.height <= 40);
    }

    #[test]
    fn plain_mode_keeps_line_breaks_and_ignores_markdown() {
        let l = layout("**a**\nb", false, 200, 1000, &mut Fake, 100);
        assert_eq!(texts(&l), vec!["**a**", "b"]);
    }

    #[test]
    fn heading_is_larger_and_code_block_has_background() {
        let l = layout("# Hi\n```\nx\n```", true, 200, 1000, &mut Fake, 100);
        assert!(l.cmds.iter().any(|c| matches!(c, Cmd::Text { font, .. } if *font == F_H1)));
        assert!(l.cmds.iter().any(|c| matches!(c, Cmd::Rect { kind: RectKind::Code, .. })));
    }
}
