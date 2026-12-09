//! A small, linear-time regular-expression matcher for the `grep` tool.
//!
//! The crate has no regex dependency, so this implements the commonly used
//! subset of Rust `regex` syntax with a Pike VM: literals, `.`, classes
//! (`[a-z]`, `[^...]`, `\d \w \s` and their negations), anchors `^ $`, word
//! boundaries `\b \B`, groups `(...)` and `(?:...)`, alternation `|`, and the
//! quantifiers `* + ? {n} {n,} {n,m}` (lazy forms are accepted). Matching is
//! line based and runs in O(line length x program size), so hostile patterns
//! cannot backtrack exponentially. Backreferences and lookaround are rejected
//! with an explanatory error.

use anyhow::{Result, bail, ensure};

const MAX_PROGRAM: usize = 20_000;
const MAX_REPEAT: u32 = 1_000;
const MAX_NESTING: usize = 64;
const META: &[char] = &[
    '\\', '.', '^', '$', '|', '?', '*', '+', '(', ')', '[', ']', '{', '}',
];

pub(super) struct Regex {
    program: Vec<Inst>,
    case_insensitive: bool,
    /// Patterns without metacharacters skip the VM.
    literal: Option<String>,
}

#[derive(Clone, Debug)]
enum Inst {
    Char(char),
    Any,
    Class(Class),
    Start,
    End,
    Boundary(bool),
    Split(usize, usize),
    Jump(usize),
    Match,
}

#[derive(Clone, Debug)]
struct Class {
    negated: bool,
    items: Vec<ClassItem>,
}

#[derive(Clone, Copy, Debug)]
enum ClassItem {
    Range(char, char),
    Digit(bool),
    Word(bool),
    Space(bool),
}

#[derive(Debug)]
enum Node {
    Empty,
    Char(char),
    Any,
    Class(Class),
    Start,
    End,
    Boundary(bool),
    Concat(Vec<Node>),
    Alt(Vec<Node>),
    Repeat(Box<Node>, u32, Option<u32>),
}

impl Regex {
    pub(super) fn new(pattern: &str, case_insensitive: bool) -> Result<Self> {
        ensure!(!pattern.is_empty(), "pattern must be nonempty");
        ensure!(
            !pattern.contains('\n'),
            "pattern cannot contain a newline; grep matches one line at a time"
        );
        if !pattern.contains(META) {
            let literal = if case_insensitive {
                pattern.to_lowercase()
            } else {
                pattern.to_owned()
            };
            return Ok(Self {
                program: Vec::new(),
                case_insensitive,
                literal: Some(literal),
            });
        }
        let mut parser = Parser {
            chars: pattern.chars().collect(),
            position: 0,
            depth: 0,
            case_insensitive,
        };
        let node = parser.parse_alternation()?;
        if parser.position < parser.chars.len() {
            bail!("unmatched ) in pattern; escape it as \\)");
        }
        let case_insensitive = parser.case_insensitive;
        let mut compiler = Compiler {
            program: Vec::new(),
            case_insensitive,
        };
        compiler.emit(&node)?;
        compiler.program.push(Inst::Match);
        Ok(Self {
            program: compiler.program,
            case_insensitive,
            literal: None,
        })
    }

    pub(super) fn is_match(&self, text: &str) -> bool {
        if let Some(literal) = &self.literal {
            return if self.case_insensitive {
                text.to_lowercase().contains(literal.as_str())
            } else {
                text.contains(literal.as_str())
            };
        }
        let mut current = Threads::new(self.program.len());
        let mut next = Threads::new(self.program.len());
        let mut stack = Vec::new();
        let mut previous = None;
        let mut chars = text.chars().peekable();
        loop {
            let upcoming = chars.peek().copied();
            // Starting a thread at every position makes the search unanchored.
            if self.add(&mut current, &mut stack, 0, previous, upcoming) {
                return true;
            }
            let Some(ch) = chars.next() else {
                return false;
            };
            let folded = if self.case_insensitive { fold(ch) } else { ch };
            let following = chars.peek().copied();
            next.clear();
            for &pc in &current.dense {
                let consumed = match &self.program[pc] {
                    Inst::Char(expected) => *expected == folded,
                    Inst::Any => true,
                    Inst::Class(class) => class.matches(ch, self.case_insensitive),
                    _ => false,
                };
                if consumed && self.add(&mut next, &mut stack, pc + 1, Some(ch), following) {
                    return true;
                }
            }
            std::mem::swap(&mut current, &mut next);
            previous = Some(ch);
        }
    }

    /// Follow empty transitions from `pc`; true when a match is reachable.
    fn add(
        &self,
        threads: &mut Threads,
        stack: &mut Vec<usize>,
        pc: usize,
        previous: Option<char>,
        next: Option<char>,
    ) -> bool {
        stack.clear();
        stack.push(pc);
        while let Some(pc) = stack.pop() {
            if !threads.insert(pc) {
                continue;
            }
            match &self.program[pc] {
                Inst::Match => return true,
                Inst::Jump(target) => stack.push(*target),
                Inst::Split(first, second) => {
                    stack.push(*second);
                    stack.push(*first);
                }
                Inst::Start if previous.is_none() => stack.push(pc + 1),
                Inst::End if next.is_none() => stack.push(pc + 1),
                Inst::Boundary(wanted) if (is_word(previous) != is_word(next)) == *wanted => {
                    stack.push(pc + 1)
                }
                _ => {}
            }
        }
        false
    }
}

struct Threads {
    dense: Vec<usize>,
    present: Vec<bool>,
}

impl Threads {
    fn new(size: usize) -> Self {
        Self {
            dense: Vec::with_capacity(size),
            present: vec![false; size],
        }
    }

    fn insert(&mut self, pc: usize) -> bool {
        if self.present[pc] {
            return false;
        }
        self.present[pc] = true;
        self.dense.push(pc);
        true
    }

    fn clear(&mut self) {
        for pc in self.dense.drain(..) {
            self.present[pc] = false;
        }
    }
}

fn fold(ch: char) -> char {
    if ch.is_ascii() {
        ch.to_ascii_lowercase()
    } else {
        ch.to_lowercase().next().unwrap_or(ch)
    }
}

fn is_word(ch: Option<char>) -> bool {
    ch.is_some_and(|ch| ch.is_alphanumeric() || ch == '_')
}

impl Class {
    fn matches(&self, ch: char, case_insensitive: bool) -> bool {
        let contains = |ch: char| self.items.iter().any(|item| item.matches(ch));
        let found = contains(ch)
            || (case_insensitive
                && (contains(fold(ch)) || ch.to_uppercase().next().is_some_and(contains)));
        found != self.negated
    }
}

impl ClassItem {
    fn matches(self, ch: char) -> bool {
        match self {
            Self::Range(low, high) => (low..=high).contains(&ch),
            Self::Digit(negated) => ch.is_ascii_digit() != negated,
            Self::Word(negated) => is_word(Some(ch)) != negated,
            Self::Space(negated) => ch.is_whitespace() != negated,
        }
    }
}

struct Parser {
    chars: Vec<char>,
    position: usize,
    depth: usize,
    case_insensitive: bool,
}

impl Parser {
    fn peek(&self) -> Option<char> {
        self.chars.get(self.position).copied()
    }

    fn eat(&mut self, expected: char) -> bool {
        if self.peek() == Some(expected) {
            self.position += 1;
            true
        } else {
            false
        }
    }

    fn next(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.position += 1;
        Some(ch)
    }

    fn parse_alternation(&mut self) -> Result<Node> {
        let mut branches = vec![self.parse_concat()?];
        while self.eat('|') {
            branches.push(self.parse_concat()?);
        }
        Ok(if branches.len() == 1 {
            branches.pop().unwrap_or(Node::Empty)
        } else {
            Node::Alt(branches)
        })
    }

    fn parse_concat(&mut self) -> Result<Node> {
        let mut items = Vec::new();
        while let Some(ch) = self.peek() {
            if ch == '|' || ch == ')' {
                break;
            }
            let atom = self.parse_atom()?;
            items.push(self.parse_quantifiers(atom)?);
        }
        Ok(Node::Concat(items))
    }

    fn parse_atom(&mut self) -> Result<Node> {
        let Some(ch) = self.next() else {
            return Ok(Node::Empty);
        };
        Ok(match ch {
            '.' => Node::Any,
            '^' => Node::Start,
            '$' => Node::End,
            '(' => self.parse_group()?,
            '[' => Node::Class(self.parse_class()?),
            '\\' => self.parse_escape()?,
            '*' | '+' | '?' => {
                bail!("quantifier {ch} has nothing to repeat; escape it as \\{ch}")
            }
            ch => Node::Char(ch),
        })
    }

    fn parse_group(&mut self) -> Result<Node> {
        self.depth += 1;
        ensure!(self.depth <= MAX_NESTING, "pattern nests groups too deeply");
        if self.eat('?') {
            match self.next() {
                Some(':') => {}
                Some('i') if self.eat(')') => {
                    self.depth -= 1;
                    self.case_insensitive = true;
                    return Ok(Node::Empty);
                }
                Some('=' | '!' | '<') => {
                    bail!("lookaround is unsupported; search for the plain text instead")
                }
                _ => bail!("unsupported group syntax; use (...) or (?:...)"),
            }
        }
        let inner = self.parse_alternation()?;
        ensure!(self.eat(')'), "unclosed ( in pattern; escape it as \\(");
        self.depth -= 1;
        Ok(inner)
    }

    fn parse_escape(&mut self) -> Result<Node> {
        let Some(ch) = self.next() else {
            bail!("pattern ends with a lone backslash");
        };
        Ok(match ch {
            'b' => Node::Boundary(true),
            'B' => Node::Boundary(false),
            'A' => Node::Start,
            'z' => Node::End,
            _ => match class_escape(ch)? {
                Escaped::Item(item) => Node::Class(Class {
                    negated: false,
                    items: vec![item],
                }),
                Escaped::Char(ch) => Node::Char(ch),
            },
        })
    }

    fn parse_class(&mut self) -> Result<Class> {
        let negated = self.eat('^');
        let mut items = Vec::new();
        let mut first = true;
        loop {
            let Some(ch) = self.next() else {
                bail!("unclosed [ in pattern; escape it as \\[");
            };
            if ch == ']' && !first {
                break;
            }
            first = false;
            if ch == '[' && self.peek() == Some(':') {
                bail!("POSIX classes like [:alpha:] are unsupported; use ranges, \\w, \\d or \\s");
            }
            let low = if ch == '\\' {
                let Some(escaped) = self.next() else {
                    bail!("unclosed [ in pattern; escape it as \\[");
                };
                match class_escape(escaped)? {
                    Escaped::Item(item) => {
                        items.push(item);
                        continue;
                    }
                    Escaped::Char(ch) => ch,
                }
            } else {
                ch
            };
            let is_range = self.peek() == Some('-')
                && self
                    .chars
                    .get(self.position + 1)
                    .is_some_and(|next| *next != ']');
            if !is_range {
                items.push(ClassItem::Range(low, low));
                continue;
            }
            self.position += 1;
            let high = match self.next() {
                Some('\\') => match self.next().map(class_escape).transpose()? {
                    Some(Escaped::Char(ch)) => ch,
                    _ => bail!("invalid range end in character class"),
                },
                Some(ch) => ch,
                None => bail!("unclosed [ in pattern"),
            };
            ensure!(low <= high, "invalid character range {low}-{high}");
            items.push(ClassItem::Range(low, high));
        }
        Ok(Class { negated, items })
    }

    fn parse_quantifiers(&mut self, mut atom: Node) -> Result<Node> {
        loop {
            let (min, max) = match self.peek() {
                Some('*') => (0, None),
                Some('+') => (1, None),
                Some('?') => (0, Some(1)),
                Some('{') => match self.counted_repetition()? {
                    Some(bounds) => {
                        atom = Node::Repeat(Box::new(atom), bounds.0, bounds.1);
                        self.eat('?');
                        continue;
                    }
                    None => return Ok(atom),
                },
                _ => return Ok(atom),
            };
            self.position += 1;
            // Lazy quantifiers match the same lines.
            self.eat('?');
            atom = Node::Repeat(Box::new(atom), min, max);
        }
    }

    /// Parse `{n}`, `{n,}` or `{n,m}` at the cursor; `None` leaves a literal `{`.
    fn counted_repetition(&mut self) -> Result<Option<(u32, Option<u32>)>> {
        let rest: String = self.chars[self.position..].iter().collect();
        let Some(end) = rest.find('}') else {
            return Ok(None);
        };
        let body = &rest[1..end];
        let parse = |text: &str| text.trim().parse::<u32>().ok();
        let bounds = match body.split_once(',') {
            None => parse(body).map(|count| (count, Some(count))),
            Some((low, "")) => parse(low).map(|low| (low, None)),
            Some((low, high)) => parse(low).zip(parse(high)).map(|(l, h)| (l, Some(h))),
        };
        let Some((min, max)) = bounds else {
            return Ok(None);
        };
        ensure!(
            max.is_none_or(|max| min <= max),
            "invalid repetition {{{body}}}"
        );
        ensure!(
            min <= MAX_REPEAT && max.is_none_or(|max| max <= MAX_REPEAT),
            "repetition counts above {MAX_REPEAT} are unsupported"
        );
        self.position += body.chars().count() + 2;
        Ok(Some((min, max)))
    }
}

enum Escaped {
    Item(ClassItem),
    Char(char),
}

fn class_escape(ch: char) -> Result<Escaped> {
    Ok(match ch {
        'd' => Escaped::Item(ClassItem::Digit(false)),
        'D' => Escaped::Item(ClassItem::Digit(true)),
        'w' => Escaped::Item(ClassItem::Word(false)),
        'W' => Escaped::Item(ClassItem::Word(true)),
        's' => Escaped::Item(ClassItem::Space(false)),
        'S' => Escaped::Item(ClassItem::Space(true)),
        'n' => Escaped::Char('\n'),
        't' => Escaped::Char('\t'),
        'r' => Escaped::Char('\r'),
        '1'..='9' => bail!("backreferences are unsupported"),
        ch if ch.is_ascii_alphanumeric() => bail!("unsupported escape \\{ch}"),
        ch => Escaped::Char(ch),
    })
}

struct Compiler {
    program: Vec<Inst>,
    case_insensitive: bool,
}

impl Compiler {
    fn push(&mut self, inst: Inst) -> usize {
        self.program.push(inst);
        self.program.len() - 1
    }

    fn emit(&mut self, node: &Node) -> Result<()> {
        match node {
            Node::Empty => {}
            Node::Char(ch) => {
                let ch = if self.case_insensitive {
                    fold(*ch)
                } else {
                    *ch
                };
                self.push(Inst::Char(ch));
            }
            Node::Any => {
                self.push(Inst::Any);
            }
            Node::Class(class) => {
                self.push(Inst::Class(class.clone()));
            }
            Node::Start => {
                self.push(Inst::Start);
            }
            Node::End => {
                self.push(Inst::End);
            }
            Node::Boundary(wanted) => {
                self.push(Inst::Boundary(*wanted));
            }
            Node::Concat(items) => {
                for item in items {
                    self.emit(item)?;
                }
            }
            Node::Alt(branches) => {
                let mut jumps = Vec::new();
                for (index, branch) in branches.iter().enumerate() {
                    if index + 1 == branches.len() {
                        self.emit(branch)?;
                        break;
                    }
                    let split = self.push(Inst::Split(0, 0));
                    self.emit(branch)?;
                    jumps.push(self.push(Inst::Jump(0)));
                    self.program[split] = Inst::Split(split + 1, self.program.len());
                }
                let end = self.program.len();
                for jump in jumps {
                    self.program[jump] = Inst::Jump(end);
                }
            }
            Node::Repeat(inner, min, max) => {
                for _ in 0..*min {
                    self.emit(inner)?;
                }
                match max {
                    None => {
                        let split = self.push(Inst::Split(0, 0));
                        self.emit(inner)?;
                        self.push(Inst::Jump(split));
                        self.program[split] = Inst::Split(split + 1, self.program.len());
                    }
                    Some(max) => {
                        let mut splits = Vec::new();
                        for _ in *min..*max {
                            splits.push(self.push(Inst::Split(0, 0)));
                            self.emit(inner)?;
                        }
                        let end = self.program.len();
                        for split in splits {
                            self.program[split] = Inst::Split(split + 1, end);
                        }
                    }
                }
            }
        }
        ensure!(
            self.program.len() <= MAX_PROGRAM,
            "pattern is too large; simplify repetitions"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::Regex;

    fn matches(pattern: &str, text: &str) -> bool {
        Regex::new(pattern, false).unwrap().is_match(text)
    }

    #[test]
    fn supports_the_common_regex_subset() {
        assert!(matches("fn main", "pub fn main() {"));
        assert!(matches(r"fn\s+\w+\(", "    fn helper(x: u8)"));
        assert!(!matches(r"fn\s+\w+\(", "    fn (x)"));
        assert!(matches("^use ", "use std::fs;"));
        assert!(!matches("^use ", "  use std::fs;"));
        assert!(matches(r";$", "let x = 1;"));
        assert!(matches("colou?r", "color"));
        assert!(matches("a(bc|de)+f", "xxabcdebcf"));
        assert!(!matches("a(bc|de)+f", "af"));
        assert!(matches(r"\bmatch\b", "a match here"));
        assert!(!matches(r"\bmatch\b", "rematched"));
        assert!(matches("[A-Z][a-z]{2,3}x", "Abcx"));
        assert!(!matches("^[A-Z][a-z]{2,3}x$", "Abcdex"));
        assert!(matches(r"[^\d\s]+", "abc"));
        assert!(!matches(r"^[^\d\s]+$", "a1"));
        assert!(matches(r"\.unwrap\(\)", "value.unwrap()"));
        assert!(matches("x{", "x{"));
        assert!(matches("(?:ab)*c.*?d", "ababcZd"));
        assert!(matches("(a*)*b", "aaaab"));
        assert!(!matches("(a*)*b", &"a".repeat(5000)));
        assert!(matches("[]a]", "]"));
        assert!(matches("[a-]", "-"));
    }

    #[test]
    fn case_insensitive_matching_folds_literals_and_classes() {
        let regex = Regex::new("hello [w]orld", true).unwrap();
        assert!(regex.is_match("HELLO World"));
        assert!(Regex::new("TODO", true).unwrap().is_match("// todo: x"));
        assert!(Regex::new("(?i)todo", false).unwrap().is_match("TODO"));
        assert!(!Regex::new("TODO", false).unwrap().is_match("todo"));
    }

    #[test]
    fn rejects_unsupported_or_malformed_patterns() {
        for pattern in [
            "",
            "(a",
            "a)",
            "[a",
            r"(\w)\1",
            "(?=x)",
            "*a",
            "a{5,2}",
            "a{2000}",
            r"\q",
            "[[:alpha:]]",
        ] {
            assert!(Regex::new(pattern, false).is_err(), "{pattern}");
        }
        assert!(Regex::new("(a{1000}){1000}", false).is_err());
    }
}
