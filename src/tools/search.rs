//! `grep` and `glob`: bounded, descriptor-relative workspace search.
//!
//! Both tools resolve their starting path through `Workspace::resolve`, the
//! same confinement `read_file` uses, then walk with `openat(O_NOFOLLOW)`
//! relative to the pinned root descriptor. Symbolic links are never followed,
//! `.git` and private Rydex state are never entered, and `.gitignore` files
//! (root and nested; the common subset of the syntax) prune the walk. `grep`
//! also skips binary, oversized, hard-linked (in confined mode) and
//! credential-like files, so it cannot reveal what `read_file` would gate
//! behind an approval.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use rustix::fs::{self, AtFlags, Dir, Mode, OFlags};
use serde::Deserialize;
use serde_json::{Value, json};

use super::matcher::Regex;
use super::{AccessRoot, FILE_LIMIT, Workspace, open_relative_directory, sensitive_file};

const GREP_DEFAULT_RESULTS: usize = 100;
const GREP_MAX_RESULTS: usize = 500;
const GREP_MAX_CONTEXT: usize = 5;
const GREP_LINE_CHARS: usize = 300;
const GREP_FILE_BYTES: u64 = 8 * 1024 * 1024;
const GREP_TOTAL_BYTES: u64 = 128 * 1024 * 1024;
const GLOB_MAX_RESULTS: usize = 500;
const GLOB_MAX_ALTERNATIVES: usize = 64;
const WALK_MAX_ENTRIES: usize = 200_000;
const WALK_TIME: Duration = Duration::from_secs(10);
const BINARY_SNIFF: usize = 8 * 1024;
const IGNORE_FILE_BYTES: u64 = 64 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct GrepArgs {
    pattern: String,
    path: Option<String>,
    glob: Option<String>,
    case_insensitive: Option<bool>,
    context: Option<usize>,
    max_results: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct GlobArgs {
    pattern: String,
    path: Option<String>,
}

/// Why a walk ended before visiting every candidate.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Stop {
    Visitor,
    Time,
    Entries,
}

#[derive(Default)]
struct Skipped {
    binary: usize,
    large: usize,
    credential: usize,
    hard_linked: usize,
    unreadable: usize,
}

struct Walker<'a> {
    workspace: &'a Workspace,
    root: &'a AccessRoot,
    started: Instant,
    entries: usize,
    stop: Option<Stop>,
}

type IgnoreChain = Rc<Vec<Rc<IgnoreSet>>>;

struct Pending {
    parent: Rc<File>,
    name: OsString,
    relative: PathBuf,
    ignores: IgnoreChain,
}

impl Workspace {
    pub(super) fn grep(&self, args: GrepArgs) -> Result<Value> {
        let regex = Regex::new(&args.pattern, args.case_insensitive.unwrap_or(false))
            .context("invalid pattern (Rust regex subset)")?;
        let filter = args.glob.as_deref().map(GlobPattern::parse).transpose()?;
        let context = args.context.unwrap_or(0);
        ensure!(
            context <= GREP_MAX_CONTEXT,
            "context must be 0 to {GREP_MAX_CONTEXT} lines"
        );
        let max_results = args
            .max_results
            .unwrap_or(GREP_DEFAULT_RESULTS)
            .clamp(1, GREP_MAX_RESULTS);
        let path = args.path.as_deref().unwrap_or(".");
        let (root, start, _) = self.resolve(Path::new(path), false)?;
        if !start.as_os_str().is_empty() && sensitive_file(&start) {
            bail!(
                "grep skips credential-like files such as {path}; use read_file, which asks for approval"
            );
        }

        let mut output = String::new();
        let mut matches = 0usize;
        let mut files = 0usize;
        let mut skipped = Skipped::default();
        let mut scanned = 0u64;
        let mut byte_budget = false;
        let mut output_full = false;
        let mut walker = Walker::new(self, root);
        walker.walk(&start, &mut |_| true, &mut |directory, name, relative| {
            if let Some(filter) = &filter
                && !filter.matches(&components(relative_to(relative, &start)))
            {
                return Ok(true);
            }
            if sensitive_file(relative) {
                skipped.credential += 1;
                return Ok(true);
            }
            let Some(bytes) = self.read_candidate(directory, name, &mut skipped, &mut scanned)?
            else {
                if scanned > GREP_TOTAL_BYTES {
                    byte_budget = true;
                    return Ok(false);
                }
                return Ok(true);
            };
            files += 1;
            let display = display_path(self, root, relative);
            let remaining = max_results - matches;
            matches += grep_file(&regex, &bytes, &display, context, remaining, &mut output);
            if output.len() > FILE_LIMIT {
                output_full = true;
                let cut = floor_char_boundary(&output, FILE_LIMIT);
                let cut = output[..cut].rfind('\n').map_or(0, |index| index + 1);
                output.truncate(cut);
                return Ok(false);
            }
            Ok(matches < max_results)
        })?;

        let mut notes = Vec::new();
        if matches == 0 {
            notes.push(format!("No matches in {files} searched files."));
        }
        if output_full {
            notes.push(
                "Output reached 64 KiB; narrow the search with path, glob or a more specific pattern."
                    .to_owned(),
            );
        } else if matches >= max_results {
            notes.push(format!(
                "Stopped at max_results={max_results}; more matches may exist. Narrow with path or glob, or raise max_results (up to {GREP_MAX_RESULTS})."
            ));
        }
        if byte_budget {
            notes.push("Stopped after scanning 128 MiB; narrow the path or glob.".to_owned());
        }
        notes.extend(walker.stop_note());
        notes.extend(skipped.note());
        let mut result = json!({"matches":matches,"results":output});
        if !notes.is_empty() {
            result["note"] = json!(notes.join(" "));
        }
        Ok(result)
    }

    pub(super) fn glob(&self, args: GlobArgs) -> Result<Value> {
        let pattern = GlobPattern::parse(&args.pattern)?;
        let path = args.path.as_deref().unwrap_or(".");
        let (root, start, _) = self.resolve(Path::new(path), false)?;
        let mut found = Vec::new();
        let mut walker = Walker::new(self, root);
        walker.walk(
            &start,
            &mut |relative| pattern.could_contain(&components(relative_to(relative, &start))),
            &mut |_, _, relative| {
                if pattern.matches(&components(relative_to(relative, &start))) {
                    found.push(display_path(self, root, relative));
                }
                Ok(found.len() <= GLOB_MAX_RESULTS)
            },
        )?;
        let truncated = found.len() > GLOB_MAX_RESULTS;
        found.truncate(GLOB_MAX_RESULTS);
        found.sort_unstable();
        let mut notes = Vec::new();
        if found.is_empty() {
            notes.push("No files match.".to_owned());
        }
        if truncated {
            notes.push(format!(
                "Showing the first {GLOB_MAX_RESULTS} matches; use a narrower pattern or path."
            ));
        }
        notes.extend(walker.stop_note());
        let mut result = json!({"count":found.len(),"files":found});
        if !notes.is_empty() {
            result["note"] = json!(notes.join(" "));
        }
        Ok(result)
    }

    /// Open a regular file without following links and read it if it is a
    /// small, non-binary candidate. `Ok(None)` means skipped.
    fn read_candidate(
        &self,
        directory: &File,
        name: &OsStr,
        skipped: &mut Skipped,
        scanned: &mut u64,
    ) -> Result<Option<Vec<u8>>> {
        let Ok(file) = fs::openat(
            directory,
            name,
            OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        ) else {
            skipped.unreadable += 1;
            return Ok(None);
        };
        let file = File::from(file);
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Ok(None);
        }
        if self.check_sandbox && metadata.nlink() != 1 {
            skipped.hard_linked += 1;
            return Ok(None);
        }
        if metadata.len() > GREP_FILE_BYTES {
            skipped.large += 1;
            return Ok(None);
        }
        *scanned += metadata.len();
        if *scanned > GREP_TOTAL_BYTES {
            return Ok(None);
        }
        let mut bytes = Vec::new();
        if file.take(GREP_FILE_BYTES).read_to_end(&mut bytes).is_err() {
            skipped.unreadable += 1;
            return Ok(None);
        }
        if bytes[..bytes.len().min(BINARY_SNIFF)].contains(&0) {
            skipped.binary += 1;
            return Ok(None);
        }
        Ok(Some(bytes))
    }
}

/// Append matches in one file to `output`; returns how many matched lines
/// were reported (at most `remaining`).
fn grep_file(
    regex: &Regex,
    bytes: &[u8],
    display: &str,
    context: usize,
    remaining: usize,
    output: &mut String,
) -> usize {
    let text = String::from_utf8_lossy(bytes);
    let mut lines: Vec<&str> = text.split('\n').collect();
    if lines.last() == Some(&"") {
        lines.pop();
    }
    let lines: Vec<&str> = lines
        .into_iter()
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .collect();
    let hits: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter(|(_, line)| regex.is_match(line))
        .map(|(index, _)| index)
        .take(remaining)
        .collect();
    let mut printed: Option<usize> = None;
    for &hit in &hits {
        let from = hit.saturating_sub(context);
        let from = printed.map_or(from, |last| from.max(last + 1));
        let to = (hit + context).min(lines.len() - 1);
        if context > 0 && !output.is_empty() && printed.is_none_or(|last| from > last + 1) {
            output.push_str("--\n");
        }
        for (index, line) in lines.iter().enumerate().take(to + 1).skip(from) {
            let separator = if hits.binary_search(&index).is_ok() {
                ':'
            } else {
                '-'
            };
            output.push_str(&format!(
                "{display}{separator}{}{separator} {}\n",
                index + 1,
                clip_line(line)
            ));
        }
        printed = Some(to.max(printed.unwrap_or(0)));
    }
    hits.len()
}

fn clip_line(line: &str) -> std::borrow::Cow<'_, str> {
    match line.char_indices().nth(GREP_LINE_CHARS) {
        Some((cut, _)) => format!("{}…", &line[..cut]).into(),
        None => line.into(),
    }
}

fn floor_char_boundary(text: &str, index: usize) -> usize {
    let mut index = index.min(text.len());
    while !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

fn display_path(workspace: &Workspace, root: &AccessRoot, relative: &Path) -> String {
    if std::ptr::eq(root, &workspace.roots[0]) {
        relative.to_string_lossy().into_owned()
    } else {
        root.path.join(relative).to_string_lossy().into_owned()
    }
}

/// `path` relative to the search start; a file start yields its name.
fn relative_to<'a>(path: &'a Path, start: &Path) -> &'a Path {
    match path.strip_prefix(start) {
        Ok(rest) if !rest.as_os_str().is_empty() => rest,
        _ => path.file_name().map_or(path, Path::new),
    }
}

fn components(path: &Path) -> Vec<String> {
    path.components()
        .map(|component| component.as_os_str().to_string_lossy().into_owned())
        .collect()
}

impl Skipped {
    fn note(&self) -> Option<String> {
        let parts: Vec<String> = [
            (
                self.credential,
                "credential-like (use read_file, which asks first)",
            ),
            (self.binary, "binary"),
            (self.large, "over 8 MiB"),
            (self.hard_linked, "hard-linked"),
            (self.unreadable, "unreadable"),
        ]
        .into_iter()
        .filter(|(count, _)| *count > 0)
        .map(|(count, label)| format!("{count} {label}"))
        .collect();
        (!parts.is_empty()).then(|| format!("Skipped files: {}.", parts.join(", ")))
    }
}

impl<'a> Walker<'a> {
    fn new(workspace: &'a Workspace, root: &'a AccessRoot) -> Self {
        Self {
            workspace,
            root,
            started: Instant::now(),
            entries: 0,
            stop: None,
        }
    }

    fn stop_note(&self) -> Option<String> {
        match self.stop? {
            Stop::Visitor => None,
            Stop::Time => Some(format!(
                "Search stopped after {} seconds; results are partial. Narrow the path or glob.",
                WALK_TIME.as_secs()
            )),
            Stop::Entries => Some(format!(
                "Search stopped after {WALK_MAX_ENTRIES} directory entries; results are partial. Narrow the path or glob."
            )),
        }
    }

    fn protected(&self, relative: &Path) -> bool {
        let absolute = self.root.path.join(relative);
        self.workspace
            .protected_state
            .iter()
            .any(|private| absolute.starts_with(private))
    }

    /// Visit regular files under `start` (or `start` itself when it is a file)
    /// in sorted order. `enter` may prune directories; `visit` returns false
    /// to stop the walk.
    fn walk(
        &mut self,
        start: &Path,
        enter: &mut dyn FnMut(&Path) -> bool,
        visit: &mut dyn FnMut(&File, &OsStr, &Path) -> Result<bool>,
    ) -> Result<()> {
        // Ignore files between the root and the start still apply.
        let mut ignores = Vec::new();
        let mut ancestor = PathBuf::new();
        if let Some(set) = IgnoreSet::load(&self.root.directory, &ancestor) {
            ignores.push(Rc::new(set));
        }
        let parents: Vec<_> = start.parent().map(components_of).unwrap_or_default();
        for part in parents {
            ancestor.push(part);
            if let Ok(directory) = open_relative_directory(&self.root.directory, &ancestor)
                && let Some(set) = IgnoreSet::load(&directory, &ancestor)
            {
                ignores.push(Rc::new(set));
            }
        }
        let ignores = Rc::new(ignores);

        let directory = if start.as_os_str().is_empty() {
            self.root.directory.try_clone()?
        } else {
            let parent = open_relative_directory(
                &self.root.directory,
                start.parent().unwrap_or_else(|| Path::new("")),
            )?;
            let name = start.file_name().context("a path is required")?;
            let stat = fs::statat(&parent, name, AtFlags::SYMLINK_NOFOLLOW)
                .with_context(|| format!("open {}", start.display()))?;
            match fs::FileType::from_raw_mode(stat.st_mode) {
                fs::FileType::RegularFile => {
                    if visit(&parent, name, start)? {
                        return Ok(());
                    }
                    self.stop = Some(Stop::Visitor);
                    return Ok(());
                }
                fs::FileType::Directory => File::from(
                    fs::openat(
                        &parent,
                        name,
                        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                        Mode::empty(),
                    )
                    .with_context(|| format!("open directory {}", start.display()))?,
                ),
                fs::FileType::Symlink => bail!("symbolic links are not followed"),
                _ => bail!("expected a regular file or directory"),
            }
        };
        let mut stack = Vec::new();
        self.scan(
            directory,
            start.to_path_buf(),
            ignores,
            &mut stack,
            enter,
            visit,
        )?;
        while self.stop.is_none() {
            let Some(pending) = stack.pop() else { break };
            let Ok(directory) = fs::openat(
                pending.parent.as_ref(),
                &pending.name,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            ) else {
                continue;
            };
            self.scan(
                File::from(directory),
                pending.relative,
                pending.ignores,
                &mut stack,
                enter,
                visit,
            )?;
        }
        Ok(())
    }

    fn scan(
        &mut self,
        directory: File,
        relative: PathBuf,
        ignores: IgnoreChain,
        stack: &mut Vec<Pending>,
        enter: &mut dyn FnMut(&Path) -> bool,
        visit: &mut dyn FnMut(&File, &OsStr, &Path) -> Result<bool>,
    ) -> Result<()> {
        let ignores = match IgnoreSet::load(&directory, &relative) {
            Some(set) => {
                let mut chain = ignores.as_ref().clone();
                chain.push(Rc::new(set));
                Rc::new(chain)
            }
            None => ignores,
        };
        let mut entries = Vec::new();
        for entry in Dir::read_from(&directory)? {
            let Ok(entry) = entry else { continue };
            let name = entry.file_name().to_bytes();
            if matches!(name, b"." | b".." | b".git") {
                continue;
            }
            entries.push((OsStr::from_bytes(name).to_os_string(), entry.file_type()));
        }
        entries.sort_unstable_by(|left, right| left.0.cmp(&right.0));
        let directory = Rc::new(directory);
        let mut subdirectories = Vec::new();
        for (name, kind) in entries {
            self.entries += 1;
            if self.entries > WALK_MAX_ENTRIES {
                self.stop = Some(Stop::Entries);
                return Ok(());
            }
            if self.started.elapsed() > WALK_TIME {
                self.stop = Some(Stop::Time);
                return Ok(());
            }
            let kind = match kind {
                fs::FileType::Unknown => {
                    match fs::statat(directory.as_ref(), &name, AtFlags::SYMLINK_NOFOLLOW) {
                        Ok(stat) => fs::FileType::from_raw_mode(stat.st_mode),
                        Err(_) => continue,
                    }
                }
                kind => kind,
            };
            let child = relative.join(&name);
            match kind {
                fs::FileType::Directory => {
                    if !self.protected(&child) && !ignored(&ignores, &child, true) && enter(&child)
                    {
                        subdirectories.push((name, child));
                    }
                }
                fs::FileType::RegularFile => {
                    if self.protected(&child) || ignored(&ignores, &child, false) {
                        continue;
                    }
                    if !visit(directory.as_ref(), &name, &child)? {
                        self.stop = Some(Stop::Visitor);
                        return Ok(());
                    }
                }
                // Symbolic links, sockets and devices are never followed.
                _ => {}
            }
        }
        for (name, child) in subdirectories.into_iter().rev() {
            stack.push(Pending {
                parent: Rc::clone(&directory),
                name,
                relative: child,
                ignores: Rc::clone(&ignores),
            });
        }
        Ok(())
    }
}

fn components_of(path: &Path) -> Vec<OsString> {
    path.components()
        .map(|component| component.as_os_str().to_os_string())
        .collect()
}

fn ignored(chain: &[Rc<IgnoreSet>], relative: &Path, is_dir: bool) -> bool {
    chain
        .iter()
        .rev()
        .find_map(|set| set.matches(relative, is_dir))
        .unwrap_or(false)
}

/// One `.gitignore` file. Supports comments, `!` negation, trailing `/` for
/// directories, anchoring by an inner or leading `/`, and `*`, `?`, `[...]`
/// and `**` wildcards.
struct IgnoreSet {
    base: PathBuf,
    rules: Vec<IgnoreRule>,
}

struct IgnoreRule {
    segments: Vec<Segment>,
    anchored: bool,
    directory_only: bool,
    negated: bool,
}

impl IgnoreSet {
    fn load(directory: &File, base: &Path) -> Option<Self> {
        let file = fs::openat(
            directory,
            ".gitignore",
            OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .ok()?;
        let file = File::from(file);
        if !file.metadata().ok()?.is_file() {
            return None;
        }
        let mut text = String::new();
        file.take(IGNORE_FILE_BYTES)
            .read_to_string(&mut text)
            .ok()?;
        let set = Self::parse(&text, base);
        (!set.rules.is_empty()).then_some(set)
    }

    fn parse(text: &str, base: &Path) -> Self {
        let mut rules = Vec::new();
        for line in text.lines() {
            let line = line.trim_end();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (negated, line) = match line.strip_prefix('!') {
                Some(rest) => (true, rest),
                None => (false, line.strip_prefix('\\').unwrap_or(line)),
            };
            let (directory_only, line) = match line.strip_suffix('/') {
                Some(rest) => (true, rest),
                None => (false, line),
            };
            let anchored = line.contains('/');
            let line = line.trim_start_matches('/');
            let segments: Vec<Segment> = line
                .split('/')
                .filter(|part| !part.is_empty())
                .map(Segment::compile)
                .collect();
            if segments.is_empty() {
                continue;
            }
            rules.push(IgnoreRule {
                segments,
                anchored,
                directory_only,
                negated,
            });
        }
        Self {
            base: base.to_path_buf(),
            rules,
        }
    }

    /// `Some(true)` when the last matching rule ignores the path.
    fn matches(&self, relative: &Path, is_dir: bool) -> Option<bool> {
        let relative = relative.strip_prefix(&self.base).ok()?;
        let parts = components(relative);
        let refs: Vec<&str> = parts.iter().map(String::as_str).collect();
        let name = *refs.last()?;
        self.rules.iter().rev().find_map(|rule| {
            if rule.directory_only && !is_dir {
                return None;
            }
            let hit = if rule.anchored {
                match_segments(&rule.segments, &refs)
            } else {
                match &rule.segments[0] {
                    Segment::Recursive => true,
                    Segment::Name(tokens) => match_name(tokens, name),
                }
            };
            hit.then_some(!rule.negated)
        })
    }
}

/// A file pattern such as `*.rs`, `src/**/*.rs` or `tests/{a,b}_*.rs`.
/// Patterns without `/` match the file name at any depth.
struct GlobPattern {
    alternatives: Vec<(bool, Vec<Segment>)>,
}

#[derive(Clone, Debug)]
enum Segment {
    Recursive,
    Name(Vec<Token>),
}

#[derive(Clone, Debug)]
enum Token {
    Star,
    Any,
    Literal(char),
    Class(bool, Vec<(char, char)>),
}

impl GlobPattern {
    fn parse(text: &str) -> Result<Self> {
        let text = text.trim();
        ensure!(!text.is_empty(), "glob pattern must be nonempty");
        let text = text.strip_prefix("./").unwrap_or(text);
        ensure!(
            !text.starts_with('/'),
            "glob patterns are relative to path; use for example src/**/*.rs"
        );
        let mut alternatives = Vec::new();
        for expanded in expand_braces(text)? {
            let basename = !expanded.contains('/');
            let mut segments = Vec::new();
            for part in expanded
                .split('/')
                .filter(|part| !part.is_empty() && *part != ".")
            {
                ensure!(part != "..", "glob patterns cannot leave path");
                ensure!(part != ".git", "Git internals are outside the tool scope");
                let segment = Segment::compile(part);
                if matches!(segment, Segment::Recursive)
                    && matches!(segments.last(), Some(Segment::Recursive))
                {
                    continue;
                }
                segments.push(segment);
            }
            ensure!(!segments.is_empty(), "glob pattern must name files");
            alternatives.push((basename, segments));
        }
        Ok(Self { alternatives })
    }

    fn matches(&self, path: &[String]) -> bool {
        let refs: Vec<&str> = path.iter().map(String::as_str).collect();
        let Some(name) = refs.last() else {
            return false;
        };
        self.alternatives.iter().any(|(basename, segments)| {
            if *basename {
                match &segments[0] {
                    Segment::Recursive => true,
                    Segment::Name(tokens) => match_name(tokens, name),
                }
            } else {
                match_segments(segments, &refs)
            }
        })
    }

    /// Whether files below directory `path` could match, to prune the walk.
    fn could_contain(&self, path: &[String]) -> bool {
        let refs: Vec<&str> = path.iter().map(String::as_str).collect();
        self.alternatives
            .iter()
            .any(|(basename, segments)| *basename || prefix_could_match(segments, &refs))
    }
}

fn expand_braces(text: &str) -> Result<Vec<String>> {
    let mut pending = vec![text.to_owned()];
    let mut done = Vec::new();
    while let Some(item) = pending.pop() {
        let Some((open, close)) = brace_group(&item) else {
            done.push(item);
            continue;
        };
        let (prefix, body, suffix) = (&item[..open], &item[open + 1..close], &item[close + 1..]);
        let mut depth = 0;
        let mut start = 0;
        let mut options = Vec::new();
        for (index, ch) in body.char_indices() {
            match ch {
                '{' => depth += 1,
                '}' => depth -= 1,
                ',' if depth == 0 => {
                    options.push(&body[start..index]);
                    start = index + 1;
                }
                _ => {}
            }
        }
        options.push(&body[start..]);
        for option in options {
            pending.push(format!("{prefix}{option}{suffix}"));
        }
        ensure!(
            pending.len() + done.len() <= GLOB_MAX_ALTERNATIVES,
            "glob pattern expands to too many alternatives"
        );
    }
    done.reverse();
    Ok(done)
}

/// The first `{...}` group that contains a top-level comma.
fn brace_group(text: &str) -> Option<(usize, usize)> {
    let bytes = text.as_bytes();
    for open in (0..bytes.len()).filter(|index| bytes[*index] == b'{') {
        let mut depth = 0;
        let mut comma = false;
        for (index, byte) in bytes.iter().enumerate().skip(open) {
            match byte {
                b'{' => depth += 1,
                b'}' => {
                    depth -= 1;
                    if depth == 0 {
                        if comma {
                            return Some((open, index));
                        }
                        break;
                    }
                }
                b',' if depth == 1 => comma = true,
                _ => {}
            }
        }
    }
    None
}

impl Segment {
    fn compile(text: &str) -> Self {
        if text == "**" {
            return Self::Recursive;
        }
        let chars: Vec<char> = text.chars().collect();
        let mut tokens = Vec::new();
        let mut index = 0;
        while index < chars.len() {
            let ch = chars[index];
            index += 1;
            match ch {
                '*' => {
                    if !matches!(tokens.last(), Some(Token::Star)) {
                        tokens.push(Token::Star);
                    }
                }
                '?' => tokens.push(Token::Any),
                '\\' if index < chars.len() => {
                    tokens.push(Token::Literal(chars[index]));
                    index += 1;
                }
                '[' => match parse_glob_class(&chars[index..]) {
                    Some((token, used)) => {
                        tokens.push(token);
                        index += used;
                    }
                    None => tokens.push(Token::Literal('[')),
                },
                ch => tokens.push(Token::Literal(ch)),
            }
        }
        Self::Name(tokens)
    }
}

/// Parse the body of a `[...]` class; returns the token and characters used
/// including the closing bracket.
fn parse_glob_class(chars: &[char]) -> Option<(Token, usize)> {
    let mut index = 0;
    let negated = matches!(chars.first(), Some('!' | '^'));
    if negated {
        index += 1;
    }
    let mut ranges = Vec::new();
    let mut first = true;
    while index < chars.len() {
        let ch = chars[index];
        if ch == ']' && !first {
            return Some((Token::Class(negated, ranges), index + 1));
        }
        first = false;
        if index + 2 < chars.len() && chars[index + 1] == '-' && chars[index + 2] != ']' {
            ranges.push((ch, chars[index + 2]));
            index += 3;
        } else {
            ranges.push((ch, ch));
            index += 1;
        }
    }
    None
}

fn token_matches(token: &Token, ch: char) -> bool {
    match token {
        Token::Star => true,
        Token::Any => true,
        Token::Literal(expected) => *expected == ch,
        Token::Class(negated, ranges) => {
            ranges
                .iter()
                .any(|(low, high)| (*low..=*high).contains(&ch))
                != *negated
        }
    }
}

/// Wildcard match of one path component, linear in practice.
fn match_name(tokens: &[Token], name: &str) -> bool {
    let chars: Vec<char> = name.chars().collect();
    let (mut token, mut index) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while index < chars.len() {
        if token < tokens.len() && matches!(tokens[token], Token::Star) {
            star = Some((token, index));
            token += 1;
        } else if token < tokens.len() && token_matches(&tokens[token], chars[index]) {
            token += 1;
            index += 1;
        } else if let Some((star_token, star_index)) = star {
            token = star_token + 1;
            index = star_index + 1;
            star = Some((star_token, star_index + 1));
        } else {
            return false;
        }
    }
    tokens[token..]
        .iter()
        .all(|token| matches!(token, Token::Star))
}

fn match_segments(pattern: &[Segment], path: &[&str]) -> bool {
    match pattern.first() {
        None => path.is_empty(),
        Some(Segment::Recursive) => {
            (0..=path.len()).any(|skip| match_segments(&pattern[1..], &path[skip..]))
        }
        Some(Segment::Name(tokens)) => {
            !path.is_empty()
                && match_name(tokens, path[0])
                && match_segments(&pattern[1..], &path[1..])
        }
    }
}

fn prefix_could_match(pattern: &[Segment], path: &[&str]) -> bool {
    if path.is_empty() {
        return true;
    }
    match pattern.first() {
        None => false,
        Some(Segment::Recursive) => true,
        Some(Segment::Name(tokens)) => {
            match_name(tokens, path[0]) && prefix_could_match(&pattern[1..], &path[1..])
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn glob(pattern: &str, path: &str) -> bool {
        GlobPattern::parse(pattern)
            .unwrap()
            .matches(&components(Path::new(path)))
    }

    #[test]
    fn glob_patterns_cover_names_recursion_classes_and_braces() {
        assert!(glob("*.rs", "src/tools/search.rs"));
        assert!(!glob("*.rs", "src/tools/search.rsx"));
        assert!(glob("src/**/*.rs", "src/tools/search.rs"));
        assert!(glob("src/**/*.rs", "src/main.rs"));
        assert!(!glob("src/*.rs", "src/tools/search.rs"));
        assert!(glob("**/mod.rs", "a/b/mod.rs"));
        assert!(glob("{src,tests}/*.rs", "tests/run.rs"));
        assert!(!glob("{src,tests}/*.rs", "docs/run.rs"));
        assert!(glob("file?.[ch]", "file1.c"));
        assert!(!glob("file?.[!ch]", "file1.c"));
        assert!(glob("*a*b*c", "xaxbxbxc"));
        let pattern = GlobPattern::parse("src/**/*.rs").unwrap();
        assert!(pattern.could_contain(&components(Path::new("src/tools"))));
        assert!(!pattern.could_contain(&components(Path::new("target"))));
        for bad in ["", "/etc/*", "../*", ".git/*"] {
            assert!(GlobPattern::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn gitignore_rules_anchor_negate_and_scope_directories() {
        let set = IgnoreSet::parse(
            "# comment\n/target\n*.log\n!keep.log\nbuild/\ndocs/*.tmp\n",
            Path::new(""),
        );
        assert_eq!(set.matches(Path::new("target"), true), Some(true));
        assert_eq!(set.matches(Path::new("src/target"), true), None);
        assert_eq!(set.matches(Path::new("a/b.log"), false), Some(true));
        assert_eq!(set.matches(Path::new("keep.log"), false), Some(false));
        assert_eq!(set.matches(Path::new("x/build"), true), Some(true));
        assert_eq!(set.matches(Path::new("x/build"), false), None);
        assert_eq!(set.matches(Path::new("docs/a.tmp"), false), Some(true));
        assert_eq!(set.matches(Path::new("src/docs/a.tmp"), false), None);
        let nested = IgnoreSet::parse("*.gen\n", Path::new("sub"));
        assert_eq!(nested.matches(Path::new("sub/x.gen"), false), Some(true));
        assert_eq!(nested.matches(Path::new("x.gen"), false), None);
    }
}
