/// Output formatting for search results.
///
/// Supports heading/flat/JSON/vimgrep formats, color control,
/// context lines, null separators, and trimming.
use std::io::{self, Write};
use std::time::Instant;

/// A match span paired with its position in the original span list.
type IndexedSpan = (usize, (usize, usize));

/// A single match result.
pub struct Match {
    pub file: String,
    pub line_number: usize,
    pub content: String,
    /// 1-based byte columns of each match in `content`, in source-byte terms.
    pub columns: Vec<usize>,
    /// Byte ranges of the matches inside `content`, used for highlighting,
    /// per-match `--vimgrep` rows, and JSON `submatches`.
    pub spans: Vec<(usize, usize)>,
    /// Byte offset of the start of `content` within the file (JSON only).
    pub absolute_offset: usize,
    /// Bytes of line terminator stripped from `content`. `-M/--max-columns`
    /// measures the line including its terminator, as ripgrep does.
    pub terminator_len: usize,
    /// 1-based first and last source lines of the `-U --replace` block this
    /// row was rewritten from. Context gaps are measured from these, since
    /// the rewrite can print more or fewer lines than it replaced.
    pub block: Option<(usize, usize)>,
    /// A block whose rewrite printed nothing. It still opens the file's
    /// heading and moves the context position past the block.
    pub hidden: bool,
    /// `--json --replace`: each span's expanded replacement, parallel to
    /// `spans`.
    pub replacements: Option<Vec<String>>,
    /// Source bytes of a line that is not valid UTF-8. JSON reports these as
    /// base64 `bytes`, as ripgrep does.
    pub raw: Option<RawLine>,
}

/// The undecoded bytes of a line, without its terminator, and its match spans
/// in source-byte terms.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RawLine {
    pub bytes: Vec<u8>,
    pub spans: Vec<(usize, usize)>,
}

impl Match {
    /// Column reported by `--column`, which is the first match on the line.
    fn column(&self) -> Option<usize> {
        self.columns.first().copied()
    }
}

/// A context (non-matching) line surrounding a match.
pub struct ContextLine {
    pub file: String,
    pub line_number: usize,
    pub content: String,
    /// Byte offset of the start of `content` within the file (JSON only).
    pub absolute_offset: usize,
    /// See [`Match::terminator_len`].
    pub terminator_len: usize,
    /// See [`Match::raw`].
    pub raw: Option<Vec<u8>>,
}

/// ANSI escape wrapping a matched substring: bold red, as ripgrep does.
const MATCH_COLOR: &str = "\x1b[1;31m";
const COLOR_RESET: &str = "\x1b[0m";

#[derive(Clone, Copy, PartialEq, Eq)]
#[cfg_attr(test, derive(Default))]
pub enum ColorMode {
    #[cfg_attr(test, default)]
    Auto,
    Always,
    Never,
}

impl ColorMode {
    /// Whether highlighting will actually be emitted.
    ///
    /// Mirrors the decision [`OutputWriter::new`] makes, so callers can tell
    /// ahead of time whether match spans are going to be used for anything.
    pub fn is_enabled(self) -> bool {
        match self {
            Self::Auto => atty_check(),
            Self::Always => true,
            Self::Never => false,
        }
    }

    pub fn from_str_opt(s: &str) -> Option<Self> {
        match s {
            "auto" => Some(Self::Auto),
            "always" => Some(Self::Always),
            "never" => Some(Self::Never),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum OutputFormat {
    Heading,
    Flat,
    Json,
    Vimgrep,
    FilesOnly,
    Count,
}

pub struct OutputConfig {
    pub format: OutputFormat,
    pub color: ColorMode,
    pub heading: Option<bool>,
    pub null: bool,
    pub trim: bool,
    pub no_filename: bool,
    pub no_line_number: bool,
    /// Whether `-A`/`-B`/`-C` asked for context lines.
    ///
    /// Gates the `--` separator: without context, a gap between two matching
    /// lines is the normal case, and ripgrep prints nothing between them.
    pub context: bool,
    /// `-o/--only-matching`: each row is one match, and its offset is where
    /// that match starts rather than where its line does.
    pub only_matching: bool,
    /// `--column`: prefix each matching line with its first match's column.
    pub column: bool,
    /// `-b/--byte-offset`: prefix each line with its 0-based byte offset.
    pub byte_offset: bool,
    /// `-M/--max-columns`: suppress lines longer than this many bytes.
    pub max_columns: Option<usize>,
    /// `--max-columns-preview`: print a truncated preview instead of dropping
    /// an over-long line entirely.
    pub max_columns_preview: bool,
    /// Whether every match on a line was located, so that the note printed for
    /// an over-long line can say how many matches it held, as in ripgrep.
    pub count_omitted_matches: bool,
    /// `--context-separator` / `--no-context-separator`. `None` suppresses it.
    pub context_separator: Option<String>,
    /// Whether the `--` between files is written as soon as a file reports a
    /// line, even if `--replace` then hides every row the file reports.
    ///
    /// ripgrep decides this by how it searches. One file at a time (with
    /// `--sort`, `-j1` or a single CPU), its printer writes the separator when
    /// a file reports its first line. In parallel, it buffers each file's
    /// output and writes the separator only before a buffer that holds some.
    pub eager_file_separator: bool,
    /// `--field-match-separator`, between the fields of a matching line.
    pub field_match_separator: String,
    /// `--field-context-separator`, between the fields of a context line.
    pub field_context_separator: String,
    /// `--path-separator`, substituted for the platform separator in paths.
    pub path_separator: Option<String>,
    /// How to reconstruct the printed path from a search-root-relative one.
    pub path_display: PathDisplay,
    /// `--line-buffered`: flush after every line.
    pub line_buffered: bool,
}

/// How to render the path of a file found under a search argument.
///
/// ripgrep builds output paths by pushing onto the path the user typed, so the
/// argument survives verbatim into every printed path.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum PathDisplay {
    /// No path argument: print the path relative to the current directory.
    #[default]
    Bare,
    /// A directory argument, as typed and already terminated with a separator.
    /// The relative remainder is appended to it.
    Prefix(String),
    /// A single-file argument, as typed. Printed verbatim.
    Exact(String),
}

impl PathDisplay {
    /// The path printed for `file`, which is relative to the search argument.
    pub fn render(&self, file: &str) -> String {
        match self {
            PathDisplay::Exact(path) => path.clone(),
            PathDisplay::Prefix(prefix) => format!("{prefix}{}", native_separators(file)),
            PathDisplay::Bare => native_separators(file),
        }
    }

    /// The search argument itself, `.` if there was none.
    pub fn root(&self) -> &str {
        match self {
            PathDisplay::Exact(path) => path,
            PathDisplay::Prefix(prefix) => match prefix.trim_end_matches(std::path::is_separator) {
                "" => prefix,
                path => path,
            },
            PathDisplay::Bare => ".",
        }
    }
}

impl Default for OutputConfig {
    fn default() -> Self {
        Self {
            format: OutputFormat::Heading,
            color: ColorMode::Auto,
            heading: None,
            null: false,
            trim: false,
            no_filename: false,
            no_line_number: false,
            context: false,
            only_matching: false,
            column: false,
            byte_offset: false,
            max_columns: None,
            max_columns_preview: false,
            count_omitted_matches: false,
            context_separator: Some("--".to_string()),
            eager_file_separator: false,
            field_match_separator: ":".to_string(),
            field_context_separator: "-".to_string(),
            path_separator: None,
            path_display: PathDisplay::Bare,
            line_buffered: false,
        }
    }
}

impl OutputConfig {
    /// Whether output is a count of matching lines or files.
    #[allow(dead_code)]
    pub fn is_count(&self) -> bool {
        self.format == OutputFormat::Count
    }
}

/// Running totals for ripgrep-compatible JSON `stats` objects.
#[derive(Default, Clone, Copy)]
struct Stats {
    searches: u64,
    searches_with_match: u64,
    bytes_searched: u64,
    bytes_printed: u64,
    matched_lines: u64,
    matches: u64,
}

impl Stats {
    fn add(&mut self, other: &Self) {
        self.searches += other.searches;
        self.searches_with_match += other.searches_with_match;
        self.bytes_searched += other.bytes_searched;
        self.bytes_printed += other.bytes_printed;
        self.matched_lines += other.matched_lines;
        self.matches += other.matches;
    }

    fn to_json(self, elapsed: std::time::Duration) -> serde_json::Value {
        serde_json::json!({
            "elapsed": duration_json(elapsed),
            "searches": self.searches,
            "searches_with_match": self.searches_with_match,
            "bytes_searched": self.bytes_searched,
            "bytes_printed": self.bytes_printed,
            "matched_lines": self.matched_lines,
            "matches": self.matches,
        })
    }
}

fn duration_json(d: std::time::Duration) -> serde_json::Value {
    serde_json::json!({
        "secs": d.as_secs(),
        "nanos": d.subsec_nanos(),
        "human": format!("{:.6}s", d.as_secs_f64()),
    })
}

/// Walk `i` back to the nearest UTF-8 character boundary at or below it.
///
/// Match offsets from the regex engine always land on boundaries, but clamping
/// them after `--trim` shifts content can land mid-character, and slicing there
/// would panic.
fn floor_boundary(s: &str, i: usize) -> usize {
    let mut i = i.min(s.len());
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

pub struct OutputWriter {
    config: OutputConfig,
    stdout: io::BufWriter<io::Stdout>,
    current_file: Option<String>,
    use_color: bool,
    use_heading: bool,
    /// Track the last line we printed for context-gap detection.
    last_printed_line: Option<(String, usize)>,
    /// Whether any line has been written yet. ripgrep only separates one
    /// file's context output from the next once something was written, so a
    /// file whose `--replace` rewrites printed nothing earns no `--`.
    printed_any: bool,
    /// A file boundary whose `--` waits until the next file prints something.
    /// See [`OutputConfig::eager_file_separator`].
    pending_file_separator: bool,
    started: Instant,
    /// Start of the file currently open in JSON mode. ripgrep's per-file `end`
    /// stats report time spent on that file, so this is reset per file and
    /// `started` is left to the final `summary`.
    file_started: Instant,
    /// Stats for the file currently open in JSON mode.
    file_stats: Stats,
    /// Line number of the last `match` event emitted for the current file.
    ///
    /// ripgrep's `matched_lines` counts distinct matching lines, so a line that
    /// produces several events must only be counted once.
    last_json_match_line: Option<usize>,
    total_stats: Stats,
    /// Size of the file currently being searched, for per-file JSON stats.
    pending_bytes_searched: u64,
    /// Offset of the first NUL byte in the file currently open in JSON mode.
    ///
    /// ripgrep reports this in the `end` message so consumers can tell a binary
    /// hit apart from a plain text one; the human-readable printer says
    /// "binary file matches" instead.
    current_binary_offset: Option<u64>,
    all_bytes_searched: u64,
    all_searches: u64,
    total_matches: u64,
    total_matched_lines: u64,
    /// Matching lines of the files reported so far, for `--max-results`.
    reported_lines: u64,
}

impl OutputWriter {
    pub fn new(config: OutputConfig) -> Self {
        let is_tty = atty_check();
        let use_color = match config.color {
            ColorMode::Auto => is_tty,
            ColorMode::Always => true,
            ColorMode::Never => false,
        };
        let use_heading = match config.heading {
            // Every `--vimgrep` row names its file, even under `--heading`.
            _ if config.format == OutputFormat::Vimgrep => false,
            Some(h) => h,
            None => is_tty && config.format != OutputFormat::Flat,
        };
        Self {
            config,
            stdout: io::BufWriter::new(io::stdout()),
            current_file: None,
            use_color,
            use_heading,
            last_printed_line: None,
            printed_any: false,
            pending_file_separator: false,
            started: Instant::now(),
            file_started: Instant::now(),
            file_stats: Stats::default(),
            last_json_match_line: None,
            total_stats: Stats::default(),
            pending_bytes_searched: 0,
            current_binary_offset: None,
            all_bytes_searched: 0,
            all_searches: 0,
            total_matches: 0,
            total_matched_lines: 0,
            reported_lines: 0,
        }
    }

    /// The matching lines of the files reported across the invocation.
    pub fn reported_lines(&self) -> u64 {
        self.reported_lines
    }

    /// Count a reported file's matching lines towards `--max-results`. These
    /// are lines of the source, however its matches are printed.
    pub fn note_reported_lines(&mut self, lines: u64) {
        self.reported_lines += lines;
    }

    pub fn match_totals(&self) -> (u64, u64) {
        (self.total_matches, self.total_matched_lines)
    }

    /// Text stats are per search root; JSON stats still span the invocation.
    pub fn reset_match_totals(&mut self) {
        self.total_matches = 0;
        self.total_matched_lines = 0;
    }

    pub fn note_matches(&mut self, matches: u64, matched_lines: u64) {
        self.total_matches += matches;
        self.total_matched_lines += matched_lines;
    }

    pub fn is_json(&self) -> bool {
        self.config.format == OutputFormat::Json
    }

    /// Switch to the path spelling of the next command-line argument.
    ///
    /// One writer spans the whole invocation so that stats accumulate and a
    /// single JSON `summary` is emitted, but each path argument is echoed the
    /// way the user typed it, so this part of the config is per argument.
    pub fn set_path_display(&mut self, path_display: PathDisplay) {
        self.config.path_display = path_display;
    }

    /// How paths under the current search argument are printed.
    pub fn path_display(&self) -> &PathDisplay {
        &self.config.path_display
    }

    /// Record that a file of `bytes` length is about to be searched.
    pub fn note_bytes_searched(&mut self, bytes: u64) {
        self.set_file_bytes_searched(bytes);
        self.all_bytes_searched += bytes;
        self.all_searches += 1;
    }

    /// The files and bytes counted as searched so far, for [`Self::restore_work`].
    pub fn work_counted(&self) -> (u64, u64) {
        (self.all_bytes_searched, self.all_searches)
    }

    /// Forget work counted since `counted` was taken. A search that is given
    /// up before it reported anything is done again another way, which counts
    /// the same files itself.
    pub fn restore_work(&mut self, counted: (u64, u64)) {
        (self.all_bytes_searched, self.all_searches) = counted;
    }

    /// Remote work is counted before rendering, including files without rows.
    pub fn set_file_bytes_searched(&mut self, bytes: u64) {
        self.pending_bytes_searched = bytes;
    }

    /// Report that a matching file was suppressed because it looks binary.
    ///
    /// ripgrep prefixes the note with the file name the same way it prefixes a
    /// match line, and omits it entirely when file names are suppressed.
    ///
    /// In JSON mode there is no note: ripgrep emits the matches as usual and
    /// records the offset on the `end` message instead, so record it here and
    /// let the caller go on to print the matches.
    pub fn write_binary_note(&mut self, file: &str, offset: usize) -> io::Result<()> {
        if self.is_json() {
            self.ensure_json_begin(file)?;
            self.current_binary_offset = Some(offset as u64);
            return Ok(());
        }
        let note = format!("binary file matches (found \"\\0\" byte around offset {offset})");
        if self.config.no_filename {
            writeln!(self.stdout, "{note}")
        } else {
            writeln!(self.stdout, "{}: {note}", self.display_path(file))
        }
    }

    /// Emit ripgrep's `begin` message when a new file starts producing output,
    /// closing the previous file's `end` message first.
    fn ensure_json_begin(&mut self, file: &str) -> io::Result<()> {
        if self.current_file.as_deref() == Some(file) {
            return Ok(());
        }
        self.finish_json_file()?;
        let msg = serde_json::json!({
            "type": "begin",
            "data": { "path": { "text": self.display_path(file) } },
        });
        let line = format!("{msg}\n");
        self.file_stats.searches = 1;
        self.file_stats.bytes_searched = self.pending_bytes_searched;
        self.file_stats.bytes_printed += line.len() as u64;
        self.stdout.write_all(line.as_bytes())?;
        self.current_file = Some(file.to_string());
        self.file_started = Instant::now();
        self.last_printed_line = None;
        self.last_json_match_line = None;
        Ok(())
    }

    fn finish_json_file(&mut self) -> io::Result<()> {
        let Some(file) = self.current_file.take() else {
            return Ok(());
        };
        // Keyed off emitted match events rather than `matches`, which counts
        // submatch spans and is legitimately 0 for an inverted match that did
        // produce output.
        if self.file_stats.matched_lines > 0 {
            self.file_stats.searches_with_match = 1;
        }
        let binary_offset = match self.current_binary_offset.take() {
            Some(off) => serde_json::Value::from(off),
            None => serde_json::Value::Null,
        };
        let msg = serde_json::json!({
            "type": "end",
            "data": {
                "path": { "text": self.display_path(&file) },
                "binary_offset": binary_offset,
                "stats": self.file_stats.to_json(self.file_started.elapsed()),
            },
        });
        let line = format!("{msg}\n");
        // ripgrep totals bytes_printed before writing `end`, so neither `end`
        // nor `summary` counts itself.
        self.stdout.write_all(line.as_bytes())?;
        self.total_stats.add(&self.file_stats);
        self.file_stats = Stats::default();
        self.last_json_match_line = None;
        Ok(())
    }

    /// Write a context separator (`--`) when there's a gap between printed lines.
    ///
    /// Only meaningful when context is being displayed. Without `-A`/`-B`/`-C`,
    /// non-adjacent matching lines are the normal case and ripgrep prints
    /// nothing between them; emitting `--` there would also corrupt
    /// `--vimgrep` quickfix parsing and `-o` pipelines.
    ///
    /// A gap arises two ways, and ripgrep marks both: a jump between line
    /// numbers *within* a file, and the transition from one file's context
    /// block to the next. Only the first was handled here, so piped context
    /// output was missing one `--` per file boundary - 808 of them across a
    /// Substrate-sized tree. In heading mode there is no separator, because the
    /// blank line before the next heading already does that job.
    ///
    /// Unless [`OutputConfig::eager_file_separator`] is set, a file boundary's
    /// `--` waits until the new file prints something, so a file whose rows are
    /// all hidden by `--replace` adds none.
    pub fn write_context_separator(&mut self, file: &str, line_num: usize) -> io::Result<()> {
        if self.is_json() || !self.config.context {
            return Ok(());
        }
        let Some(sep) = self.config.context_separator.clone() else {
            return Ok(());
        };
        let Some((last_file, last_line)) = &self.last_printed_line else {
            return Ok(());
        };
        let gap_within_file = last_file == file && line_num > last_line + 1;
        let new_file = last_file != file && !self.use_heading && self.printed_any;
        if new_file && !self.config.eager_file_separator {
            self.pending_file_separator = true;
        } else if gap_within_file || new_file {
            self.write_pending_file_separator()?;
            writeln!(self.stdout, "{sep}")?;
            self.printed_any = true;
        }
        Ok(())
    }

    /// Write a file boundary's deferred `--`, now that the file after it
    /// prints something.
    fn write_pending_file_separator(&mut self) -> io::Result<()> {
        if std::mem::take(&mut self.pending_file_separator)
            && let Some(sep) = &self.config.context_separator
        {
            writeln!(self.stdout, "{sep}")?;
        }
        Ok(())
    }

    /// Render a path the way ripgrep does.
    ///
    /// ripgrep builds output paths by pushing onto the path the user typed, so
    /// the argument survives verbatim — `rg foo ./src` prints `./src\lib.rs` on
    /// Windows — while everything appended to it uses the platform separator.
    fn display_path(&self, file: &str) -> String {
        let joined = self.config.path_display.render(file);
        match &self.config.path_separator {
            Some(sep) => joined.replace(['/', '\\'], sep),
            None => joined,
        }
    }

    /// Apply `-M/--max-columns`: the note to print instead of an over-long
    /// line, or `None` if the line is within the limit.
    ///
    /// ripgrep measures the line *including* its terminator, so an 80-byte line
    /// in an LF file is over a limit of 80 but the same text on a final,
    /// unterminated line is not. It also measures the *original* line, so a
    /// preview still reports how many bytes were dropped from the full line. A
    /// suppressed line is still printed, as a placeholder that names whether it
    /// was a match or context, or how many matches it held if they were located.
    ///
    /// `matched` is the row of a matching line and `spans` its matches inside
    /// `content`, without those that `--trim` cut off. A `--vimgrep` row of a
    /// rewritten block holds its own match only, and as in ripgrep its preview
    /// counts no other.
    fn omit_long_line(
        &self,
        content: &str,
        terminator_len: usize,
        matched: Option<&Match>,
        spans: &[(usize, usize)],
    ) -> Option<String> {
        let limit = self.config.max_columns?;
        if content.len() + terminator_len <= limit {
            return None;
        }
        let located = matched.filter(|_| self.config.count_omitted_matches);
        let matches = located.map_or(0, |m| m.spans.len());
        Some(if self.config.max_columns_preview {
            let cut = floor_boundary(content, limit);
            let preview = &content[..cut];
            if matches > 0 {
                let more = spans.iter().filter(|&&(start, _)| start >= cut).count();
                let noun = if more == 1 { "match" } else { "matches" };
                format!("{preview} [... {more} more {noun}]")
            } else {
                format!("{preview} [... omitted end of long line]")
            }
        } else if let Some(m) = matched {
            // `-o` prints one match, and a rewritten block's rows do not know
            // how many it held.
            if matches > 0 && !self.config.only_matching && m.block.is_none() {
                format!("[Omitted long line with {matches} matches]")
            } else {
                "[Omitted long matching line]".to_string()
            }
        } else {
            "[Omitted long context line]".to_string()
        })
    }

    /// The `file:line:col:offset:` prefix shared by match and context lines.
    fn field_prefix(
        &self,
        file: &str,
        line_number: usize,
        column: Option<usize>,
        offset: usize,
        is_match: bool,
    ) -> String {
        let sep = if is_match {
            &self.config.field_match_separator
        } else {
            &self.config.field_context_separator
        };
        let mut out = String::new();
        let heading_active = self.use_heading && !self.config.no_filename;
        if !heading_active && !self.config.no_filename {
            out.push_str(&self.display_path(file));
            // ripgrep's `-0` terminates the path field with NUL in every mode.
            out.push_str(if self.config.null { "\0" } else { sep });
        }
        if !self.config.no_line_number {
            if self.use_color {
                out.push_str(&format!("\x1b[32m{line_number}\x1b[0m"));
            } else {
                out.push_str(&line_number.to_string());
            }
            out.push_str(sep);
        }
        // An inverted match has no column to report.
        if self.config.column
            && let Some(column) = column
        {
            out.push_str(&column.to_string());
            out.push_str(sep);
        }
        if self.config.byte_offset {
            out.push_str(&offset.to_string());
            out.push_str(sep);
        }
        out
    }

    /// Write a context (non-matching) line.
    pub fn write_context_line(&mut self, ctx: &ContextLine) -> io::Result<()> {
        if self.is_json() {
            self.ensure_json_begin(&ctx.file)?;
            let (content, _) = self.trim_adjust(&ctx.content, &[]);
            let raw = ctx
                .raw
                .as_deref()
                .map(|raw| self.trim_raw(&ctx.content, raw, &[], &[]).0);
            let msg = serde_json::json!({
                "type": "context",
                "data": {
                    "path": { "text": self.display_path(&ctx.file) },
                    "lines": json_line(content, raw.as_deref(), ctx.terminator_len),
                    "line_number": ctx.line_number,
                    "absolute_offset": ctx.absolute_offset,
                    "submatches": [],
                },
            });
            let line = format!("{msg}\n");
            self.file_stats.bytes_printed += line.len() as u64;
            self.stdout.write_all(line.as_bytes())?;
            self.last_printed_line = Some((ctx.file.clone(), ctx.line_number));
            return Ok(());
        }

        self.write_pending_file_separator()?;
        if !self.config.no_filename {
            self.ensure_heading(&ctx.file)?;
        }
        let (content, _) = self.trim_adjust(&ctx.content, &[]);
        let omitted = self.omit_long_line(content, ctx.terminator_len, None, &[]);
        let content = omitted.as_deref().unwrap_or(content);
        let prefix =
            self.field_prefix(&ctx.file, ctx.line_number, None, ctx.absolute_offset, false);
        writeln!(self.stdout, "{prefix}{content}")?;
        self.printed_any = true;
        self.last_printed_line = Some((ctx.file.clone(), ctx.line_number));
        self.maybe_flush()
    }

    pub fn write_match(&mut self, m: &Match) -> io::Result<()> {
        // The context position moves past the whole source block, however
        // many lines its rewrite printed.
        let last_line = m.block.map_or(m.line_number, |(_, last)| last);
        if m.hidden {
            // ripgrep prints a file's heading before rendering its first
            // match, even when the rewrite then leaves nothing to print.
            if matches!(
                self.config.format,
                OutputFormat::Heading | OutputFormat::Flat
            ) && !self.config.no_filename
            {
                self.ensure_heading(&m.file)?;
            }
            self.last_printed_line = Some((m.file.clone(), last_line));
            return self.maybe_flush();
        }
        self.write_pending_file_separator()?;
        let (content, kept) = self.trim_adjust_indexed(&m.content, &m.spans);
        let spans: Vec<(usize, usize)> = kept.iter().map(|&(_, span)| span).collect();
        let content = content.to_string();
        match self.config.format {
            OutputFormat::Heading | OutputFormat::Flat => {
                if !self.config.no_filename {
                    self.ensure_heading(&m.file)?;
                }
                let rendered = self.render_line(m, &content, &spans);
                let prefix =
                    self.field_prefix(&m.file, m.line_number, m.column(), m.absolute_offset, true);
                writeln!(self.stdout, "{prefix}{rendered}")?;
            }
            OutputFormat::Vimgrep => {
                // ripgrep emits one row per match, not per matching line, so
                // editors can step through every hit. An inverted match has no
                // position, and `-o` has already made a row of each match.
                let rendered = self.render_line(m, &content, &spans);
                let single = m.columns.is_empty() || self.config.only_matching;
                let mut write_row = |column, offset| {
                    let prefix = self.field_prefix(&m.file, m.line_number, column, offset, true);
                    writeln!(self.stdout, "{prefix}{rendered}")
                };
                if single {
                    write_row(m.column(), m.absolute_offset)?;
                } else {
                    for &column in &m.columns {
                        write_row(Some(column), m.absolute_offset + column.saturating_sub(1))?;
                    }
                }
            }
            OutputFormat::Json => {
                self.ensure_json_begin(&m.file)?;
                // As in ripgrep, a line that is not valid UTF-8 is reported as
                // base64 `lines.bytes`, and then `start`/`end` and
                // non-UTF-8 submatches are in source bytes. Otherwise they
                // index `lines.text` as emitted.
                let raw = m.raw.as_ref().map(|raw| {
                    let indices: Vec<usize> = kept.iter().map(|&(i, _)| i).collect();
                    self.trim_raw(&m.content, &raw.bytes, &raw.spans, &indices)
                });
                let submatches: Vec<serde_json::Value> = kept
                    .iter()
                    .enumerate()
                    .map(|(k, &(i, (s, e)))| {
                        let (matched, s, e) = match &raw {
                            Some((bytes, spans)) => {
                                let (s, e) = spans.get(k).copied().unwrap_or((s, e));
                                let bytes = bytes.get(s..e).unwrap_or_default();
                                (json_data(std::str::from_utf8(bytes).ok(), bytes), s, e)
                            }
                            None => (serde_json::json!({ "text": &content[s..e] }), s, e),
                        };
                        let mut submatch = serde_json::json!({
                            "match": matched,
                            "start": s,
                            "end": e,
                        });
                        // ripgrep reports what `--replace` would put in place
                        // of each match, next to the match itself.
                        if let Some(texts) = &m.replacements {
                            submatch["replacement"] = serde_json::json!({
                                "text": texts.get(i).map_or("", String::as_str),
                            });
                        }
                        submatch
                    })
                    .collect();
                // ripgrep counts distinct matching *lines* here, not emitted
                // events, so a line that produced more than one event (a
                // multiline pattern re-reporting it, say) is only counted once.
                if self.last_json_match_line != Some(m.line_number) {
                    self.file_stats.matched_lines += 1;
                    self.last_json_match_line = Some(m.line_number);
                }
                // Count submatch spans, not lines. An inverted match emits a
                // line with no spans, and ripgrep counts those as zero matches
                // while still reporting a non-zero `matched_lines`.
                self.file_stats.matches += submatches.len() as u64;
                let msg = serde_json::json!({
                    "type": "match",
                    "data": {
                        "path": { "text": self.display_path(&m.file) },
                        "lines": json_line(
                            &content,
                            raw.as_ref().map(|(bytes, _)| bytes.as_slice()),
                            m.terminator_len,
                        ),
                        "line_number": m.line_number,
                        "absolute_offset": m.absolute_offset,
                        "submatches": submatches,
                    },
                });
                let line = format!("{msg}\n");
                self.file_stats.bytes_printed += line.len() as u64;
                self.stdout.write_all(line.as_bytes())?;
            }
            OutputFormat::FilesOnly | OutputFormat::Count => {}
        }
        self.printed_any = true;
        self.last_printed_line = Some((m.file.clone(), last_line));
        self.maybe_flush()
    }

    pub fn write_file(&mut self, path: &str) -> io::Result<()> {
        let path = self.display_path(path);
        if self.config.null {
            write!(self.stdout, "{path}\0")?;
        } else {
            writeln!(self.stdout, "{path}")?;
        }
        self.maybe_flush()
    }

    pub fn write_count(&mut self, file: &str, count: usize) -> io::Result<()> {
        if self.config.no_filename {
            writeln!(self.stdout, "{count}")?;
        } else {
            let file = self.display_path(file);
            let sep = if self.config.null {
                "\0"
            } else {
                &self.config.field_match_separator
            };
            writeln!(self.stdout, "{file}{sep}{count}")?;
        }
        self.maybe_flush()
    }

    /// Honour `--line-buffered` so a pipeline sees results as they are found.
    fn maybe_flush(&mut self) -> io::Result<()> {
        if self.config.line_buffered {
            self.stdout.flush()?;
        }
        Ok(())
    }

    /// Flush buffered output, closing any file left open in JSON mode.
    ///
    /// Called once per searched path. The JSON `summary` covers the whole
    /// invocation, so it is emitted by [`OutputWriter::finish`] instead.
    pub fn flush(&mut self) -> io::Result<()> {
        if self.is_json() {
            self.finish_json_file()?;
        }
        self.stdout.flush()
    }

    /// End the invocation, emitting ripgrep's single JSON `summary` event.
    ///
    /// ripgrep emits exactly one summary no matter how many paths were named,
    /// so this runs after the last path rather than after each one.
    pub fn finish(&mut self) -> io::Result<()> {
        if self.is_json() {
            self.finish_json_file()?;
            let elapsed = self.started.elapsed();
            // Per-file `end` stats only cover files that produced output;
            // the summary covers everything that was searched.
            self.total_stats.searches = self.all_searches;
            self.total_stats.bytes_searched = self.all_bytes_searched;
            let msg = serde_json::json!({
                "type": "summary",
                "data": {
                    "elapsed_total": duration_json(elapsed),
                    "stats": self.total_stats.to_json(elapsed),
                },
            });
            writeln!(self.stdout, "{msg}")?;
        }
        self.stdout.flush()
    }

    /// The text of a matching line: its note if `-M` omits it, otherwise the
    /// line with its matches highlighted.
    fn render_line(&self, m: &Match, content: &str, spans: &[(usize, usize)]) -> String {
        self.omit_long_line(content, m.terminator_len, Some(m), spans)
            .unwrap_or_else(|| self.highlight(content, spans))
    }

    /// Wrap each matched range in `content` with the match color.
    fn highlight(&self, content: &str, spans: &[(usize, usize)]) -> String {
        if !self.use_color || spans.is_empty() {
            return content.to_string();
        }
        let mut out = String::with_capacity(content.len() + spans.len() * 12);
        let mut pos = 0;
        for &(start, end) in spans {
            let start = floor_boundary(content, start).max(pos);
            let end = floor_boundary(content, end).max(start);
            if start > pos {
                out.push_str(&content[pos..start]);
            }
            if end > start {
                out.push_str(MATCH_COLOR);
                out.push_str(&content[start..end]);
                out.push_str(COLOR_RESET);
            }
            pos = end;
        }
        out.push_str(&content[pos..]);
        out
    }

    fn ensure_heading(&mut self, file: &str) -> io::Result<()> {
        if !self.use_heading {
            return Ok(());
        }
        if self.current_file.as_deref() != Some(file) {
            if self.current_file.is_some() {
                writeln!(self.stdout)?;
            }
            let shown = self.display_path(file);
            // With `-0` ripgrep ends the heading with NUL instead of a newline.
            let end = if self.config.null { "\0" } else { "\n" };
            if self.use_color {
                write!(self.stdout, "\x1b[35m{shown}\x1b[0m{end}")?;
            } else {
                write!(self.stdout, "{shown}{end}")?;
            }
            self.printed_any = true;
            self.current_file = Some(file.to_string());
            self.last_printed_line = None;
        }
        Ok(())
    }

    /// Apply `--trim`, shifting match spans to stay aligned with the content.
    fn trim_adjust<'a>(
        &self,
        s: &'a str,
        spans: &[(usize, usize)],
    ) -> (&'a str, Vec<(usize, usize)>) {
        let (content, kept) = self.trim_adjust_indexed(s, spans);
        (content, kept.into_iter().map(|(_, span)| span).collect())
    }

    /// [`trim_adjust`](Self::trim_adjust), pairing each surviving span with
    /// its index in `spans`, since trimming can drop spans.
    fn trim_adjust_indexed<'a>(
        &self,
        s: &'a str,
        spans: &[(usize, usize)],
    ) -> (&'a str, Vec<IndexedSpan>) {
        if !self.trims() {
            return (s, spans.iter().copied().enumerate().collect());
        }
        let delta = leading_ascii_whitespace(s);
        let trimmed = &s[delta..];
        let adjusted = spans
            .iter()
            .enumerate()
            .filter_map(|(i, &(a, b))| {
                let a = a.saturating_sub(delta).min(trimmed.len());
                let b = b.saturating_sub(delta).min(trimmed.len());
                (b > a).then_some((i, (a, b)))
            })
            .collect();
        (trimmed, adjusted)
    }

    /// Whether `--trim` applies. ripgrep's JSON printer reports lines as they
    /// are, so offsets keep indexing the source line.
    fn trims(&self) -> bool {
        self.config.trim && !self.is_json()
    }

    /// Apply `--trim` to a line's source bytes as
    /// [`trim_adjust_indexed`](Self::trim_adjust_indexed) trims its text,
    /// keeping the spans at `kept`. Trimmed whitespace is ASCII, so it has
    /// the same length in both.
    fn trim_raw(
        &self,
        content: &str,
        raw: &[u8],
        spans: &[(usize, usize)],
        kept: &[usize],
    ) -> (Vec<u8>, Vec<(usize, usize)>) {
        let lead = if self.trims() {
            leading_ascii_whitespace(content).min(raw.len())
        } else {
            0
        };
        let bytes = raw[lead..].to_vec();
        let spans = kept
            .iter()
            .map(|&i| {
                let (a, b) = spans.get(i).copied().unwrap_or_default();
                let clamp = |x: usize| x.saturating_sub(lead).min(bytes.len());
                (clamp(a), clamp(b))
            })
            .collect();
        (bytes, spans)
    }
}

/// Length of the leading ASCII whitespace that ripgrep's `--trim` removes.
/// The `\n` line terminator is never part of it, and Unicode spaces stay.
fn leading_ascii_whitespace(s: &str) -> usize {
    s.bytes()
        .take_while(|b| matches!(b, b'\t' | b'\x0B' | b'\x0C' | b'\r' | b' '))
        .count()
}

/// A JSON data object: `text` when the data is UTF-8, otherwise base64
/// `bytes`, as ripgrep reports it.
fn json_data(text: Option<&str>, bytes: &[u8]) -> serde_json::Value {
    match text {
        Some(text) => serde_json::json!({ "text": text }),
        None => serde_json::json!({ "bytes": base64_encode(bytes) }),
    }
}

/// JSON `lines` for one record, ending in the line's own terminator.
fn json_line(content: &str, raw: Option<&[u8]>, terminator_len: usize) -> serde_json::Value {
    let terminator = match terminator_len {
        0 => "",
        2 => "\r\n",
        _ => "\n",
    };
    match raw {
        Some(raw) => {
            let bytes = [raw, terminator.as_bytes()].concat();
            json_data(std::str::from_utf8(&bytes).ok(), &bytes)
        }
        None => serde_json::json!({ "text": format!("{content}{terminator}") }),
    }
}

const BASE64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Standard padded base64, as ripgrep's JSON uses.
pub(crate) fn base64_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, &b)| n | (u32::from(b) << (16 - 8 * i)));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(BASE64[((n >> (18 - 6 * i)) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// Inverse of [`base64_encode`]; `None` on malformed input.
pub(crate) fn base64_decode(text: &str) -> Option<Vec<u8>> {
    let text = text.as_bytes();
    if !text.len().is_multiple_of(4) {
        return None;
    }
    let mut out = Vec::with_capacity(text.len() / 4 * 3);
    for (index, chunk) in text.chunks(4).enumerate() {
        let pad = chunk.iter().rev().take_while(|&&c| c == b'=').count();
        if pad > 2 || (pad > 0 && index + 1 != text.len() / 4) {
            return None;
        }
        let mut n = 0u32;
        for (i, &c) in chunk[..4 - pad].iter().enumerate() {
            let value = BASE64.iter().position(|&b| b == c)? as u32;
            n |= value << (18 - 6 * i);
        }
        out.extend_from_slice(&n.to_be_bytes()[1..4 - pad]);
    }
    Some(out)
}

/// Simple TTY check using std::io::IsTerminal (stable since Rust 1.70).
pub(crate) fn atty_check() -> bool {
    use std::io::IsTerminal;
    io::stdout().is_terminal()
}

/// Convert the index's `/`-separated relative paths to the platform separator.
fn native_separators(path: &str) -> String {
    if std::path::MAIN_SEPARATOR == '/' {
        path.to_string()
    } else {
        path.replace('/', std::path::MAIN_SEPARATOR_STR)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_round_trips_and_json_lines_keep_terminators() {
        for (bytes, encoded) in [
            (&b""[..], ""),
            (b"f", "Zg=="),
            (b"fo", "Zm8="),
            (b"foo", "Zm9v"),
            (b"caf\xe9 needle\n", "Y2Fm6SBuZWVkbGUK"),
            (b"\xff\n", "/wo="),
        ] {
            assert_eq!(base64_encode(bytes), encoded);
            assert_eq!(base64_decode(encoded).as_deref(), Some(bytes));
        }
        for bad in ["Zg=", "Z===", "Zg==Zg==", "Zm9*"] {
            assert_eq!(base64_decode(bad), None, "{bad}");
        }

        assert_eq!(
            json_line("a", None, 2),
            serde_json::json!({"text": "a\r\n"})
        );
        assert_eq!(json_line("a", None, 1), serde_json::json!({"text": "a\n"}));
        assert_eq!(json_line("a", None, 0), serde_json::json!({"text": "a"}));
        assert_eq!(
            json_line("\u{fffd}", Some(b"\xff"), 1),
            serde_json::json!({"bytes": "/wo="})
        );
        assert_eq!(
            json_line("ok", Some(b"ok"), 2),
            serde_json::json!({"text": "ok\r\n"})
        );
    }
}
