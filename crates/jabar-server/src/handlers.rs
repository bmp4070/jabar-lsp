//! Query handlers.
//!
//! Two rules hold here, and both come from `docs/phase-1.md`:
//!
//! **An empty answer must be honest.** A client cannot distinguish "no such
//! symbol" from "the index is not loaded", and an agent acts on the first
//! reading — deleting code it believes is unreferenced. So a handler that
//! cannot answer returns an error, never an empty success, and records *why*
//! through [`telemetry`].
//!
//! **A truncated answer must say so.** `findReferences` on a common symbol
//! returns tens of thousands of locations; a silently clipped list makes an
//! agent believe it has seen every call site.

use std::cell::RefCell;

use lsp_types::{Location, Position, Range, SymbolInformation, SymbolKind as LspKind, Url};
use rustc_hash::{FxHashMap, FxHashSet};
use symbol_index::{Definition, PositionEncoding, SymbolIndex, SymbolKind};
use telemetry::{EmptyReason, Failure, Outcome};

use crate::line_index::{LineIndex, LinePosition, PositionEncoding as ClientEncoding};

/// Source indexes shared by every conversion in one request. Missing files are
/// cached too, so a large result set makes at most one read per path.
struct SourceCache<'a> {
    read_file: &'a dyn Fn(&str) -> Option<String>,
    indexes: RefCell<FxHashMap<String, Option<LineIndex>>>,
}

impl<'a> SourceCache<'a> {
    fn new(read_file: &'a impl Fn(&str) -> Option<String>) -> Self {
        Self { read_file, indexes: RefCell::new(FxHashMap::default()) }
    }

    fn with_index<R>(&self, path: &str, use_index: impl FnOnce(Option<&LineIndex>) -> R) -> R {
        let mut indexes = self.indexes.borrow_mut();
        if !indexes.contains_key(path) {
            let index = (self.read_file)(path).map(|text| LineIndex::new(&text));
            indexes.insert(path.to_owned(), index);
        }
        use_index(indexes.get(path).and_then(Option::as_ref))
    }
}

/// How many results a search returns before truncating.
///
/// Results are billed in context tokens, not screen space. A few dozen ranked
/// hits is what an agent can act on; a thousand is a blown context window.
pub const SEARCH_LIMIT: usize = 50;

/// A search result, with the total before truncation.
pub struct SearchResults {
    pub symbols: Vec<SymbolInformation>,
    /// The leading entries are from live or native source declarations.
    pub source_count: usize,
    /// How many matched, which may exceed `symbols.len()`.
    pub total: usize,
}

impl SearchResults {
    pub fn outcome(&self) -> Outcome {
        if self.total == 0 {
            Outcome::Empty { reason: EmptyReason::NoMatch }
        } else {
            Outcome::Answered { returned: self.symbols.len(), total: self.total }
        }
    }
}

/// Answers `workspace/symbol` from the global index.
///
/// `workspace_root` is needed to turn the index's workspace-relative paths back
/// into `file://` URIs. `read_file` supplies file text for column conversion;
/// it returns `None` for a file that cannot be read, in which case the raw
/// index columns are passed through — see [`convert_range`].
pub fn workspace_symbol(
    index: &SymbolIndex,
    query: &str,
    workspace_root: &paths::AbsPath,
    client_encoding: ClientEncoding,
    read_file: impl Fn(&str) -> Option<String>,
) -> SearchResults {
    workspace_symbol_with(index, &[], &[], query, workspace_root, client_encoding, read_file)
}

/// The same, plus definitions parsed from files the index cannot see yet.
///
/// `live` comes from the overlay. Its entries win over indexed ones for the same
/// file, because a file the client is editing is described better by what the
/// client holds than by what was built — including symbols that exist only in
/// the buffer, which is the case the overlay exists for. `shadowed_paths`
/// includes every open file, including files whose current text has no symbols.
pub fn workspace_symbol_with(
    index: &SymbolIndex,
    live: &[Definition],
    shadowed_paths: &[String],
    query: &str,
    workspace_root: &paths::AbsPath,
    client_encoding: ClientEncoding,
    read_file: impl Fn(&str) -> Option<String>,
) -> SearchResults {
    search_page(
        index,
        live,
        shadowed_paths,
        query,
        workspace_root,
        client_encoding,
        read_file,
        SEARCH_LIMIT,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn search_page(
    index: &SymbolIndex,
    live: &[Definition],
    shadowed_paths: &[String],
    query: &str,
    workspace_root: &paths::AbsPath,
    client_encoding: ClientEncoding,
    read_file: impl Fn(&str) -> Option<String>,
    limit: usize,
) -> SearchResults {
    let cache = SourceCache::new(&read_file);
    let needle = query.to_lowercase();
    let live_matches: Vec<&Definition> = live
        .iter()
        .filter(|def| !needle.is_empty() && def.name.to_lowercase().contains(&needle))
        .collect();

    // Files the overlay covers are represented entirely by it, so an indexed
    // symbol for such a file is a stale duplicate rather than an extra result.
    let shadowed: FxHashSet<&str> = shadowed_paths.iter().map(String::as_str).collect();
    let indexed_limit = limit.saturating_sub(live_matches.len());
    let (indexed, indexed_total) =
        index.search_limited(query, indexed_limit, |def| !shadowed.contains(def.path.as_str()));

    // Live first: a symbol the client just wrote is what it is most likely
    // asking about.
    let total = live_matches.len() + indexed_total;

    let convert =
        |def: &Definition| to_symbol_information(def, workspace_root, client_encoding, &cache);
    let mut symbols: Vec<_> = live_matches.into_iter().take(limit).filter_map(convert).collect();
    let source_count = symbols.len();
    symbols.extend(indexed.into_iter().take(limit - source_count).filter_map(convert));
    SearchResults { symbols, total, source_count }
}

fn to_symbol_information(
    def: &Definition,
    workspace_root: &paths::AbsPath,
    client_encoding: ClientEncoding,
    cache: &SourceCache<'_>,
) -> Option<SymbolInformation> {
    if !paths::workspace::relative(std::path::Path::new(&def.path)) {
        return None;
    }
    let abs = workspace_root.join(&def.path);
    let uri = Url::from_file_path(abs.as_str()).ok()?;
    let range = convert_range(def, client_encoding, cache);

    #[allow(deprecated)] // `deprecated` is a required field of the struct
    Some(SymbolInformation {
        name: def.name.clone(),
        kind: to_lsp_kind(def.kind),
        tags: None,
        deprecated: None,
        location: Location { uri, range },
        // The owning file, which is what a client shows beside the name. The
        // Bazel target would be more useful and is not in the index; see F15.
        container_name: def.path.rsplit('/').next().map(str::to_owned),
    })
}

/// Converts an index range into the client's negotiated encoding.
///
/// SCIP columns are UTF-16 code units (scip-java leaves the field unspecified;
/// see `symbol-index`). A UTF-8 client needs byte columns, which requires the
/// file's text — the two disagree on any line containing a non-ASCII character,
/// and the fixture's `Messages.java` exists to prove it.
///
/// When the text is unavailable the columns pass through unconverted. That is
/// wrong on non-ASCII lines, but it is wrong by a few columns in a file the
/// server cannot read, which beats dropping the result entirely.
fn convert_range(
    def: &Definition,
    client_encoding: ClientEncoding,
    cache: &SourceCache<'_>,
) -> Range {
    convert_span(&def.path, def.range, def.encoding, client_encoding, cache)
}

fn convert_span(
    path: &str,
    raw: symbol_index::Range,
    index_encoding: symbol_index::PositionEncoding,
    client_encoding: ClientEncoding,
    cache: &SourceCache<'_>,
) -> Range {
    let passthrough = Range {
        start: Position::new(raw.start_line, raw.start_col),
        end: Position::new(raw.end_line, raw.end_col),
    };

    // Identical encodings need no text and no work.
    let index_encoding = match index_encoding {
        PositionEncoding::Utf8 => ClientEncoding::Utf8,
        // UTF-32 is not something a JVM indexer emits; treating it as UTF-16
        // is wrong only for astral characters, and passthrough would be worse.
        PositionEncoding::Utf16 | PositionEncoding::Utf32 => ClientEncoding::Utf16,
    };
    if index_encoding == client_encoding {
        return passthrough;
    }

    cache.with_index(path, |line_index| {
        let Some(line_index) = line_index else {
            tracing::debug!(path, "no text for column conversion; passing columns through");
            return passthrough;
        };
        let convert = |line: u32, col: u32| -> Position {
            match line_index.offset(LinePosition::new(line, col), index_encoding) {
                Some(offset) => {
                    let converted = line_index.position(offset, client_encoding);
                    Position::new(converted.line, converted.character)
                }
                None => Position::new(line, col),
            }
        };
        Range {
            start: convert(raw.start_line, raw.start_col),
            end: convert(raw.end_line, raw.end_col),
        }
    })
}

fn to_lsp_kind(kind: SymbolKind) -> LspKind {
    match kind {
        SymbolKind::Class => LspKind::CLASS,
        SymbolKind::Interface => LspKind::INTERFACE,
        SymbolKind::Enum => LspKind::ENUM,
        SymbolKind::Method => LspKind::METHOD,
        SymbolKind::Constructor => LspKind::CONSTRUCTOR,
        SymbolKind::Field => LspKind::FIELD,
        SymbolKind::Other => LspKind::OBJECT,
    }
}

/// How many references a single response carries.
///
/// Raised from 200 after watching an agent hit the cap on Gerrit's
/// `ProjectCache` and fall back to `grep` to get "the complete picture". The
/// fallback was worse in both directions: it cost a shell command and 647 lines
/// of output instead of the 450 locations jabar already had, and it was wrong —
/// grep counted 50 `ProjectCacheImpl` matches, a different symbol, plus
/// comments and javadoc, and reported 522 as the true total.
///
/// So the cap was not saving tokens, it was spending more of them on a less
/// accurate answer.
///
/// It is now a guard against a runaway response rather than an economy: nothing
/// measured on Gerrit comes close, the worst symbol there being `Account` at
/// 2,372 references. A repo where this bites is one where the honest answer is
/// "this symbol is used everywhere", and the truncation notice on
/// `jabar/references` says so.
pub const REFERENCE_LIMIT: usize = 5000;

/// Resolved declaration locations, plus what the index knew about them.
pub struct Located {
    pub locations: Vec<Location>,
    /// The SCIP symbol, so a caller can chain another query without re-resolving.
    pub symbol: String,
}

/// Resolves the symbol under a cursor to every retained declaration site.
///
/// `position` arrives in the client's encoding and is converted to the index's
/// UTF-16 columns before lookup — the two disagree on any line with a non-ASCII
/// character, which is most lines in a real internationalised codebase.
pub fn goto_definition(
    index: &SymbolIndex,
    relative_path: &str,
    position: LinePosition,
    workspace_root: &paths::AbsPath,
    client_encoding: ClientEncoding,
    read_file: &impl Fn(&str) -> Option<String>,
) -> Option<Located> {
    let cache = SourceCache::new(read_file);
    let resolved = resolve_cursor(index, relative_path, position, client_encoding, &cache)?;
    // An ambiguous position answers with every candidate's declaration, in
    // symbol order, rather than guessing one. A plain LSP client receives a
    // `Location[]`; the extended API reports the ambiguity itself.
    let (symbol, symbols) = match resolved.selected {
        Some(symbol) => (symbol.clone(), vec![symbol]),
        None => (String::new(), resolved.candidates),
    };
    let mut locations = Vec::new();
    for symbol in &symbols {
        locations.extend(index.definition_sites(symbol).into_iter().filter_map(|def| {
            to_location(&def.path, def.range, def.encoding, workspace_root, client_encoding, &cache)
        }));
    }
    (!locations.is_empty()).then_some(Located { locations, symbol })
}

/// Materialize the request using the same cursor conversion as the in-memory handlers.
pub fn disk_view(
    disk: &symbol_index::disk::DiskDefinitionIndex,
    relative_path: &str,
    position: LinePosition,
    client_encoding: ClientEncoding,
    read_file: &impl Fn(&str) -> Option<String>,
    query: symbol_index::disk::Query,
) -> Result<SymbolIndex, symbol_index::disk::Error> {
    let mut view = disk.file_view(relative_path)?;
    let cache = SourceCache::new(read_file);
    if let Some(resolved) = resolve_cursor(&view, relative_path, position, client_encoding, &cache)
    {
        match resolved.selected {
            Some(symbol) => disk.load_symbol(&mut view, &symbol, query)?,
            // Ambiguity needs only declarations: they name the candidates and
            // let definition answer with all of them.
            None => {
                for symbol in &resolved.candidates {
                    disk.load_symbol(&mut view, symbol, symbol_index::disk::Query::Declarations)?;
                }
            }
        }
    }
    Ok(view)
}

/// References to the symbol under a cursor, ranked and capped.
///
/// The definition is included when `include_declaration` is set, which is what
/// the LSP request's own parameter asks for.
pub fn find_references(
    index: &SymbolIndex,
    relative_path: &str,
    position: LinePosition,
    include_declaration: bool,
    workspace_root: &paths::AbsPath,
    client_encoding: ClientEncoding,
    read_file: &impl Fn(&str) -> Option<String>,
) -> Option<ReferenceResults> {
    reference_page(
        index,
        relative_path,
        position,
        ReferencePage { include_declaration, limit: REFERENCE_LIMIT, after: None },
        workspace_root,
        client_encoding,
        read_file,
        |_| true,
    )
}

pub(crate) struct ReferencePage {
    pub include_declaration: bool,
    pub limit: usize,
    pub after: Option<usize>,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn reference_page(
    index: &SymbolIndex,
    relative_path: &str,
    position: LinePosition,
    page: ReferencePage,
    workspace_root: &paths::AbsPath,
    client_encoding: ClientEncoding,
    read_file: &impl Fn(&str) -> Option<String>,
    mut include: impl FnMut(&str) -> bool,
) -> Option<ReferenceResults> {
    let cache = SourceCache::new(read_file);
    let symbol = symbol_under_cursor(index, relative_path, position, client_encoding, &cache)?;
    let declarations =
        if page.include_declaration { index.definition_sites(&symbol) } else { Vec::new() };
    let references = index.references(&symbol);
    let population = declarations.len() + references.len();
    let here_dir = parent_dir(relative_path);
    // The ordinal breaks ties exactly as the previous stable sort did. It is
    // meaningful only within one immutable index and one declaration policy.
    let candidates = declarations
        .into_iter()
        .map(|d| (d.path.as_str(), d.range, d.encoding))
        .chain(references.map(|r| (r.path, r.range, r.encoding)))
        .enumerate()
        .map(|(ordinal, (path, range, encoding))| {
            let proximity = if path == relative_path {
                0
            } else if parent_dir(path) == here_dir {
                1
            } else {
                2
            };
            let rank = (proximity, path, range.start_line, range.start_col, ordinal);
            (rank, range, encoding)
        });
    let boundary = match page.after {
        Some(ordinal) => Some(candidates.clone().nth(ordinal)?.0),
        None => None,
    };

    // Discard the worse half each time the buffer fills. Linear selection
    // keeps the scan O(n) even on late pages, with only O(limit) ranked rows.
    let mut best = Vec::with_capacity(population.min(2 * page.limit));
    let mut total = 0;
    let mut remaining = 0;
    for hit in candidates {
        if !include(hit.0.1) {
            continue;
        }
        total += 1;
        if boundary.is_some_and(|rank| hit.0 <= rank) {
            continue;
        }
        remaining += 1;
        best.push(hit);
        if best.len() == 2 * page.limit {
            best.select_nth_unstable_by_key(page.limit, |hit| hit.0);
            best.truncate(page.limit);
        }
    }
    best.sort_unstable_by_key(|hit| hit.0);
    best.truncate(page.limit);
    let next = if remaining > page.limit {
        let ((_, _, _, _, ordinal), _, _) = best.last()?;
        Some(*ordinal)
    } else {
        None
    };
    let locations = best
        .into_iter()
        .filter_map(|((_, path, ..), range, encoding)| {
            to_location(path, range, encoding, workspace_root, client_encoding, &cache)
        })
        .collect();

    Some(ReferenceResults { symbol, locations, total, next, suppressed: population - total })
}

pub struct ReferenceResults {
    pub suppressed: usize,
    pub symbol: String,
    pub locations: Vec<Location>,
    /// How many exist, which may exceed `locations.len()`.
    pub total: usize,
    pub(crate) next: Option<usize>,
}

impl ReferenceResults {
    pub fn outcome(&self) -> Outcome {
        if self.total == 0 {
            Outcome::Empty { reason: EmptyReason::NoMatch }
        } else {
            Outcome::Answered { returned: self.locations.len(), total: self.total }
        }
    }
}

/// How a client-supplied cursor position resolved, with the losers kept.
pub(crate) struct CursorResolution {
    pub selected: Option<String>,
    /// Every symbol at the winning range when selection was not unique.
    pub candidates: Vec<String>,
    pub reason: symbol_index::ResolutionReason,
}

/// Resolves the symbols under a client-supplied cursor position.
fn resolve_cursor(
    index: &SymbolIndex,
    relative_path: &str,
    position: LinePosition,
    client_encoding: ClientEncoding,
    cache: &SourceCache<'_>,
) -> Option<CursorResolution> {
    // The index stores UTF-16 columns. A UTF-8 client's column is a byte
    // offset, and converting needs the file's text.
    let col = if client_encoding == ClientEncoding::Utf16 {
        position.character
    } else {
        cache.with_index(relative_path, |line_index| {
            let line_index = line_index?;
            let offset = line_index.offset(position, client_encoding)?;
            Some(line_index.position(offset, ClientEncoding::Utf16).character)
        })?
    };
    let resolved = index.resolve_at(relative_path, position.line, col);
    Some(CursorResolution {
        selected: resolved.selected.map(str::to_owned),
        candidates: resolved.candidates.into_iter().map(str::to_owned).collect(),
        reason: resolved.reason,
    })
}

/// The one SCIP symbol under a cursor, or `None` when there is none or the
/// position is ambiguous. Every positional query resolves through this, so
/// definition, references, hover, implementation and call hierarchy cannot
/// disagree about what the cursor is on.
fn symbol_under_cursor(
    index: &SymbolIndex,
    relative_path: &str,
    position: LinePosition,
    client_encoding: ClientEncoding,
    cache: &SourceCache<'_>,
) -> Option<String> {
    resolve_cursor(index, relative_path, position, client_encoding, cache)?.selected
}

/// A symbol that could be meant at an ambiguous position.
pub(crate) struct AmbiguousCandidate {
    pub kind: SymbolKind,
    pub name: String,
}

/// The symbols competing at a cursor that cannot be resolved to one of them.
///
/// `None` unless the position is genuinely ambiguous. `index` needs the
/// candidates' declarations for names and kinds; without them the symbol
/// string alone supplies both.
pub(crate) fn ambiguous_candidates(
    index: &SymbolIndex,
    relative_path: &str,
    position: LinePosition,
    client_encoding: ClientEncoding,
    read_file: &impl Fn(&str) -> Option<String>,
) -> Option<Vec<AmbiguousCandidate>> {
    let cache = SourceCache::new(read_file);
    let resolved = resolve_cursor(index, relative_path, position, client_encoding, &cache)?;
    if resolved.reason != symbol_index::ResolutionReason::Ambiguous {
        return None;
    }
    Some(
        resolved
            .candidates
            .iter()
            .map(|symbol| match index.definition(symbol) {
                Some(def) => AmbiguousCandidate { kind: def.kind, name: def.name.clone() },
                None => AmbiguousCandidate {
                    kind: symbol_index::symbol_kind_of(symbol),
                    name: symbol_index::short_name_of(symbol),
                },
            })
            .collect(),
    )
}

fn to_location(
    relative_path: &str,
    range: symbol_index::Range,
    index_encoding: symbol_index::PositionEncoding,
    workspace_root: &paths::AbsPath,
    client_encoding: ClientEncoding,
    cache: &SourceCache<'_>,
) -> Option<Location> {
    if !paths::workspace::relative(std::path::Path::new(relative_path)) {
        return None;
    }
    let abs = workspace_root.join(relative_path);
    let uri = Url::from_file_path(abs.as_str()).ok()?;
    Some(Location {
        uri,
        range: convert_span(relative_path, range, index_encoding, client_encoding, cache),
    })
}

fn parent_dir(path: &str) -> &str {
    path.rsplit_once('/').map(|(dir, _)| dir).unwrap_or("")
}

/// Documentation and signature for the symbol under a cursor.
///
/// Markdown, because every client renders it and the alternative is plain text
/// with the signature indistinguishable from the prose around it.
pub fn hover(
    index: &SymbolIndex,
    relative_path: &str,
    position: LinePosition,
    client_encoding: ClientEncoding,
    read_file: &impl Fn(&str) -> Option<String>,
) -> Option<lsp_types::Hover> {
    hover_with_source(index, relative_path, position, client_encoding, read_file)
        .map(|(hover, _)| hover)
}

/// [`hover`], also naming the file the shown signature and documentation were
/// taken from. That file can differ from the cursor's, and callers must judge
/// its freshness too: the tooltip is its content, not the cursor file's.
pub fn hover_with_source(
    index: &SymbolIndex,
    relative_path: &str,
    position: LinePosition,
    client_encoding: ClientEncoding,
    read_file: &impl Fn(&str) -> Option<String>,
) -> Option<(lsp_types::Hover, String)> {
    let cache = SourceCache::new(read_file);
    let symbol = symbol_under_cursor(index, relative_path, position, client_encoding, &cache)?;
    let def = index.definition(&symbol)?;

    let mut markdown = String::new();
    if !def.signature.is_empty() {
        // A fenced block so the client syntax-highlights it rather than
        // reflowing it as prose.
        markdown.push_str("```java\n");
        markdown.push_str(&def.signature);
        markdown.push_str("\n```");
    }
    for paragraph in &def.documentation {
        if !markdown.is_empty() {
            markdown.push_str("\n\n");
        }
        markdown.push_str(paragraph.trim());
    }
    // What a symbol implements is often the most useful thing about it and is
    // nowhere else in the response.
    if !def.implements.is_empty() {
        if !markdown.is_empty() {
            markdown.push_str("\n\n");
        }
        markdown.push_str("Implements: ");
        let names: Vec<String> =
            def.implements.iter().map(|s| symbol_index::short_name_of(s)).collect();
        markdown.push_str(&names.join(", "));
    }

    // Nothing to say is not the same as no symbol here. Returning an empty
    // hover would render as a blank tooltip; `None` lets the client fall back.
    if markdown.is_empty() {
        return None;
    }

    let source = def.path.clone();
    Some((
        lsp_types::Hover {
            contents: lsp_types::HoverContents::Markup(lsp_types::MarkupContent {
                kind: lsp_types::MarkupKind::Markdown,
                value: markdown,
            }),
            range: None,
        },
        source,
    ))
}

/// Implementations of the interface or method under a cursor.
pub fn goto_implementation(
    index: &SymbolIndex,
    relative_path: &str,
    position: LinePosition,
    workspace_root: &paths::AbsPath,
    client_encoding: ClientEncoding,
    read_file: &impl Fn(&str) -> Option<String>,
) -> Option<Vec<Location>> {
    let cache = SourceCache::new(read_file);
    let symbol = symbol_under_cursor(index, relative_path, position, client_encoding, &cache)?;
    let locations = index
        .implementors(&symbol)
        .into_iter()
        .filter_map(|def| {
            to_location(&def.path, def.range, def.encoding, workspace_root, client_encoding, &cache)
        })
        .collect();
    Some(locations)
}

/// Every symbol declared in one file, nested by enclosing scope.
pub fn document_symbols(
    index: &SymbolIndex,
    relative_path: &str,
    client_encoding: ClientEncoding,
    read_file: &impl Fn(&str) -> Option<String>,
) -> Vec<lsp_types::DocumentSymbol> {
    document_symbols_from(
        &index.definitions_in(relative_path),
        relative_path,
        client_encoding,
        read_file,
    )
}

/// The same, from definitions the caller already has — the overlay's, for a file
/// the index has not seen.
pub fn document_symbols_from(
    defs: &[&Definition],
    relative_path: &str,
    client_encoding: ClientEncoding,
    read_file: &impl Fn(&str) -> Option<String>,
) -> Vec<lsp_types::DocumentSymbol> {
    let cache = SourceCache::new(read_file);
    let converted: Vec<(usize, lsp_types::DocumentSymbol)> = defs
        .iter()
        .enumerate()
        .map(|(i, def)| (i, to_document_symbol(def, relative_path, client_encoding, &cache)))
        .collect();

    // Nest by enclosing span: a symbol whose selection range falls inside an
    // earlier symbol's declaration is a member of it. Walking a stack works
    // because `definitions_in` returns source order, so a parent always
    // precedes its members.
    let mut roots: Vec<lsp_types::DocumentSymbol> = Vec::new();
    let mut stack: Vec<(symbol_index::Range, lsp_types::DocumentSymbol)> = Vec::new();

    for (i, symbol) in converted {
        let def = defs[i];
        while let Some((span, _)) = stack.last() {
            if contains(span, &def.range) {
                break;
            }
            let (_, finished) = stack.pop().expect("just checked");
            attach(&mut stack, &mut roots, finished);
        }
        match def.enclosing {
            Some(span) => stack.push((span, symbol)),
            // No declaration span, so nothing can nest inside it.
            None => attach(&mut stack, &mut roots, symbol),
        }
    }
    while let Some((_, finished)) = stack.pop() {
        attach(&mut stack, &mut roots, finished);
    }
    roots
}

fn attach(
    stack: &mut [(symbol_index::Range, lsp_types::DocumentSymbol)],
    roots: &mut Vec<lsp_types::DocumentSymbol>,
    symbol: lsp_types::DocumentSymbol,
) {
    match stack.last_mut() {
        Some((_, parent)) => parent.children.get_or_insert_with(Vec::new).push(symbol),
        None => roots.push(symbol),
    }
}

/// Whether `outer` wholly contains `inner`.
fn contains(outer: &symbol_index::Range, inner: &symbol_index::Range) -> bool {
    let starts_after = (inner.start_line, inner.start_col) >= (outer.start_line, outer.start_col);
    let ends_before = (inner.end_line, inner.end_col) <= (outer.end_line, outer.end_col);
    starts_after && ends_before
}

fn to_document_symbol(
    def: &Definition,
    relative_path: &str,
    client_encoding: ClientEncoding,
    cache: &SourceCache<'_>,
) -> lsp_types::DocumentSymbol {
    let selection = convert_span(relative_path, def.range, def.encoding, client_encoding, cache);
    // The full declaration where the indexer gave one, otherwise the name --
    // LSP requires `range` to contain `selection_range`, so it can never be
    // narrower.
    let range = match def.enclosing {
        Some(span) => convert_span(relative_path, span, def.encoding, client_encoding, cache),
        None => selection,
    };
    #[allow(deprecated)] // `deprecated` is a required field of the struct
    lsp_types::DocumentSymbol {
        name: def.name.clone(),
        detail: (!def.signature.is_empty()).then(|| def.signature.clone()),
        kind: to_lsp_kind(def.kind),
        tags: None,
        deprecated: None,
        range,
        selection_range: selection,
        children: None,
    }
}

/// The callable under a cursor, as the item a call hierarchy starts from.
///
/// The SCIP symbol rides in `data`, which LSP preserves across the prepare →
/// calls round trip. Without it the follow-up requests would have to re-resolve
/// from a position, and the client is entitled to have moved the cursor by then.
pub fn prepare_call_hierarchy(
    index: &SymbolIndex,
    relative_path: &str,
    position: LinePosition,
    workspace_root: &paths::AbsPath,
    client_encoding: ClientEncoding,
    read_file: &impl Fn(&str) -> Option<String>,
) -> Option<lsp_types::CallHierarchyItem> {
    let cache = SourceCache::new(read_file);
    let symbol = symbol_under_cursor(index, relative_path, position, client_encoding, &cache)?;
    let cursor = (position.line, position.character);
    let def = index
        .definition_sites(&symbol)
        .into_iter()
        .find(|def| {
            if def.path != relative_path {
                return false;
            }
            let range = convert_span(&def.path, def.range, def.encoding, client_encoding, &cache);
            (range.start.line, range.start.character) <= cursor
                && cursor < (range.end.line, range.end.character)
        })
        .or_else(|| index.definition(&symbol))?;
    // Only a callable can have callers. Starting a hierarchy from a class would
    // give a tree of things that are not calls.
    if !matches!(def.kind, SymbolKind::Method | SymbolKind::Constructor) {
        return None;
    }
    to_call_item(def, workspace_root, client_encoding, &cache)
}

/// Methods that call the given one.
///
/// Every reference to the symbol sits inside some callable; that callable is a
/// caller. References outside any callable — a field initialiser, an annotation
/// — have no caller to name and are dropped rather than attributed to the
/// enclosing class.
pub fn incoming_calls(
    index: &SymbolIndex,
    site: &CallItemSite,
    workspace_root: &paths::AbsPath,
    client_encoding: ClientEncoding,
    read_file: &impl Fn(&str) -> Option<String>,
) -> Vec<lsp_types::CallHierarchyIncomingCall> {
    callers_page(
        index,
        site,
        workspace_root,
        client_encoding,
        read_file,
        0..CALL_HIERARCHY_LIMIT,
        |_| true,
    )
    .0
}

pub(crate) fn callers_page(
    index: &SymbolIndex,
    site: &CallItemSite,
    workspace_root: &paths::AbsPath,
    client_encoding: ClientEncoding,
    read_file: &impl Fn(&str) -> Option<String>,
    page: std::ops::Range<usize>,
    include: impl FnMut(&str) -> bool,
) -> (Vec<lsp_types::CallHierarchyIncomingCall>, usize) {
    if index.definition_site(&site.symbol, &site.path, site.range).is_none() {
        return (Vec::new(), 0);
    }
    let (groups, total) = index.incoming_page(&site.symbol, page, include);
    (format_callers(groups, workspace_root, client_encoding, read_file), total)
}

pub(crate) fn format_callers(
    groups: Vec<symbol_index::Caller>,
    workspace_root: &paths::AbsPath,
    client_encoding: ClientEncoding,
    read_file: &impl Fn(&str) -> Option<String>,
) -> Vec<lsp_types::CallHierarchyIncomingCall> {
    let cache = SourceCache::new(read_file);
    groups
        .into_iter()
        .filter_map(|caller| {
            let from = to_call_item(&caller.definition, workspace_root, client_encoding, &cache)?;
            let from_ranges = caller
                .sites
                .into_iter()
                .map(|(range, encoding)| {
                    convert_span(&caller.definition.path, range, encoding, client_encoding, &cache)
                })
                .collect();
            Some(lsp_types::CallHierarchyIncomingCall { from, from_ranges })
        })
        .collect()
}

/// Methods the given one calls.
pub fn outgoing_calls(
    index: &SymbolIndex,
    site: &CallItemSite,
    workspace_root: &paths::AbsPath,
    client_encoding: ClientEncoding,
    read_file: &impl Fn(&str) -> Option<String>,
) -> Vec<lsp_types::CallHierarchyOutgoingCall> {
    callees_page(
        index,
        site,
        workspace_root,
        client_encoding,
        read_file,
        0..CALL_HIERARCHY_LIMIT,
        |_| true,
    )
    .0
}

pub(crate) fn callees_page(
    index: &SymbolIndex,
    site: &CallItemSite,
    workspace_root: &paths::AbsPath,
    client_encoding: ClientEncoding,
    read_file: &impl Fn(&str) -> Option<String>,
    page: std::ops::Range<usize>,
    mut include: impl FnMut(&str) -> bool,
) -> (Vec<lsp_types::CallHierarchyOutgoingCall>, usize) {
    let cache = SourceCache::new(read_file);
    let Some(def) = index.definition_site(&site.symbol, &site.path, site.range) else {
        return (Vec::new(), 0);
    };
    // Without a declaration span there is no body to look inside.
    if def.enclosing.is_none() {
        return (Vec::new(), 0);
    }

    let mut total = 0;
    let values = index
        .references_within_callable_site(def)
        .into_iter()
        .filter_map(|(referenced, at)| {
            let callee = index.definition(referenced)?;
            if !include(&callee.path) {
                return None;
            }
            // A body mentions types and fields as well as calls. Only callables
            // belong in a call hierarchy.
            if !matches!(callee.kind, SymbolKind::Method | SymbolKind::Constructor) {
                return None;
            }
            let ordinal = total;
            total += 1;
            if !page.contains(&ordinal) {
                return None;
            }
            Some(lsp_types::CallHierarchyOutgoingCall {
                to: to_call_item(callee, workspace_root, client_encoding, &cache)?,
                // Where in *this* method the call appears.
                from_ranges: vec![convert_span(
                    &def.path,
                    at,
                    def.encoding,
                    client_encoding,
                    &cache,
                )],
            })
        })
        .collect();
    (values, total)
}

/// How many callers or callees one response carries.
///
/// Lower than the reference cap: a call hierarchy is read as a tree and expanded
/// a level at a time, so breadth past this is noise rather than context.
pub const CALL_HIERARCHY_LIMIT: usize = 100;

/// Index coordinates identifying one declaration carried across hierarchy requests.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct CallItemSite {
    pub symbol: String,
    pub path: String,
    pub range: symbol_index::Range,
}

pub fn call_item_site(item: &lsp_types::CallHierarchyItem) -> Option<CallItemSite> {
    serde_json::from_value(item.data.clone()?).ok()
}

fn to_call_item(
    def: &Definition,
    workspace_root: &paths::AbsPath,
    client_encoding: ClientEncoding,
    cache: &SourceCache<'_>,
) -> Option<lsp_types::CallHierarchyItem> {
    if !paths::workspace::relative(std::path::Path::new(&def.path)) {
        return None;
    }
    let abs = workspace_root.join(&def.path);
    let uri = lsp_types::Url::from_file_path(abs.as_str()).ok()?;
    let selection_range = convert_span(&def.path, def.range, def.encoding, client_encoding, cache);
    // LSP requires `range` to contain `selection_range`, so a definition without
    // a declaration span uses its name for both.
    let range = match def.enclosing {
        Some(span) => convert_span(&def.path, span, def.encoding, client_encoding, cache),
        None => selection_range,
    };
    Some(lsp_types::CallHierarchyItem {
        name: def.name.clone(),
        kind: to_lsp_kind(def.kind),
        tags: None,
        detail: (!def.signature.is_empty()).then(|| def.signature.clone()),
        uri,
        range,
        selection_range,
        data: Some(
            serde_json::to_value(CallItemSite {
                symbol: def.symbol.clone(),
                path: def.path.clone(),
                range: def.range,
            })
            .expect("call item site is serializable"),
        ),
    })
}

/// The outcome for a query refused because no index is loaded.
///
/// A *failure*, not an empty result, because that is what the client is sent.
/// Recording it as an empty would inflate the misleading-empty count with cases
/// where the server behaved correctly, and that number has to stay trustworthy
/// — it is the one that says the server is lying.
pub fn index_unavailable_outcome() -> Outcome {
    Outcome::Failed { failure: Failure::IndexUnavailable }
}

#[cfg(test)]
mod tests {
    use super::*;
    use protobuf::Message as _;
    use std::cell::Cell;

    fn root() -> paths::AbsPathBuf {
        paths::AbsPathBuf::try_from("/repo").expect("absolute")
    }

    fn empty_index() -> SymbolIndex {
        SymbolIndex::default()
    }

    #[test]
    fn no_match_is_reported_as_a_truthful_empty() {
        let results =
            workspace_symbol(&empty_index(), "Nothing", &root(), ClientEncoding::Utf8, |_| None);
        assert_eq!(results.total, 0);
        assert!(results.symbols.is_empty());
        // NoMatch is the one healthy empty. An unloaded index must not use it.
        assert_eq!(results.outcome(), Outcome::Empty { reason: EmptyReason::NoMatch });
        assert!(!results.outcome().is_misleading());
    }

    #[test]
    fn refusing_is_recorded_as_a_failure_not_a_misleading_empty() {
        // The server returns an LSP error when it has no index, so nothing
        // misleading reaches the client and the misleading-empty count -- the
        // number that says the server is lying -- must stay clean.
        let outcome = index_unavailable_outcome();
        assert!(!outcome.is_misleading(), "a refusal is honest");
        assert!(matches!(outcome, Outcome::Failed { .. }));
        // Whereas answering empty without knowing is the damaging case.
        assert!(Outcome::Empty { reason: EmptyReason::IndexNotReady }.is_misleading());
        assert!(!Outcome::Empty { reason: EmptyReason::NoMatch }.is_misleading());
    }

    #[test]
    fn symbol_kinds_map_to_lsp() {
        assert_eq!(to_lsp_kind(SymbolKind::Interface), LspKind::INTERFACE);
        assert_eq!(to_lsp_kind(SymbolKind::Method), LspKind::METHOD);
        assert_eq!(to_lsp_kind(SymbolKind::Other), LspKind::OBJECT);
    }

    fn definition(path: &str, name: &str, line: u32, start: u32, end: u32) -> Definition {
        Definition {
            symbol: format!("semanticdb maven . . com/acme/{name}#"),
            name: name.to_owned(),
            kind: SymbolKind::Class,
            path: path.to_owned(),
            range: symbol_index::Range {
                start_line: line,
                start_col: start,
                end_line: line,
                end_col: end,
            },
            encoding: PositionEncoding::Utf16,
            implements: Vec::new(),
            documentation: Vec::new(),
            signature: String::new(),
            enclosing: None,
        }
    }

    /// Builds an index holding one definition at a known range.
    fn index_with(path: &str, name: &str, line: u32, start: u32, end: u32) -> SymbolIndex {
        let mut index = SymbolIndex::default();
        index.insert(definition(path, name, line, start, end));
        index
    }

    #[test]
    fn utf16_columns_become_byte_columns_for_a_utf8_client() {
        // The conversion the fixture's Messages.java exists to force. On
        // `public static String grüße(String locale) {`, the identifier
        // `String` after `grüße` sits at UTF-16 columns 29..35 and UTF-8 bytes
        // 31..37, because ü and ß cost an extra byte each.
        // Verbatim from fixtures/megarepo, indentation included -- the columns
        // below come from a real SCIP shard for this line.
        let text = "  public static String grüße(String locale) {\n";
        let index = index_with("A.java", "String", 0, 29, 35);

        let results = workspace_symbol(&index, "String", &root(), ClientEncoding::Utf8, |_| {
            Some(text.to_owned())
        });
        let range = results.symbols[0].location.range;
        assert_eq!((range.start.character, range.end.character), (31, 37));

        // And the bytes at that range really are the identifier.
        assert_eq!(&text[31..37], "String");
    }

    #[test]
    fn a_utf16_client_gets_the_columns_unchanged() {
        let index = index_with("A.java", "String", 0, 29, 35);
        let results = workspace_symbol(&index, "String", &root(), ClientEncoding::Utf16, |_| {
            panic!("no file read should be needed when the encodings agree")
        });
        let range = results.symbols[0].location.range;
        assert_eq!((range.start.character, range.end.character), (29, 35));
    }

    #[test]
    fn an_unreadable_file_passes_columns_through_rather_than_dropping_the_hit() {
        let index = index_with("Gone.java", "Symbol", 3, 4, 10);
        let results = workspace_symbol(&index, "Symbol", &root(), ClientEncoding::Utf8, |_| None);
        assert_eq!(results.symbols.len(), 1, "the hit survives");
        assert_eq!(results.symbols[0].location.range.start.character, 4);
    }

    #[test]
    fn results_are_truncated_with_the_true_total_reported() {
        let mut index = SymbolIndex::default();
        for i in 0..(SEARCH_LIMIT + 25) {
            index.insert(definition(&format!("F{i}.java"), &format!("Widget{i}"), 0, 0, 1));
        }
        let results = workspace_symbol(&index, "Widget", &root(), ClientEncoding::Utf16, |_| None);

        assert_eq!(results.symbols.len(), SEARCH_LIMIT, "the response is capped");
        assert_eq!(results.total, SEARCH_LIMIT + 25, "but the true total is reported");
        assert!(results.outcome().is_truncated());
    }

    #[test]
    fn an_empty_open_file_shadows_its_stale_indexed_symbols() {
        let index = index_with("Empty.java", "Deleted", 0, 0, 7);
        let results = workspace_symbol_with(
            &index,
            &[],
            &["Empty.java".to_owned()],
            "Deleted",
            &root(),
            ClientEncoding::Utf16,
            |_| None,
        );
        assert_eq!(results.total, 0);
        assert!(results.symbols.is_empty());
    }

    #[test]
    fn same_file_results_share_one_source_index_per_request() {
        let mut index = SymbolIndex::default();
        index.insert(definition("Same.java", "Alpha", 0, 2, 7));
        index.insert(definition("Same.java", "Beta", 0, 8, 12));
        let reads = Cell::new(0);
        let results = workspace_symbol(&index, "a", &root(), ClientEncoding::Utf8, |_| {
            reads.set(reads.get() + 1);
            Some("é Alpha Beta\n".to_owned())
        });
        assert_eq!(results.symbols.len(), 2);
        assert_eq!(reads.get(), 1);
        let columns: Vec<_> =
            results.symbols.iter().map(|s| s.location.range.start.character).collect();
        assert_eq!(columns, [3, 9]);

        let results = workspace_symbol(&index, "a", &root(), ClientEncoding::Utf16, |_| {
            panic!("matching encodings need no source read")
        });
        let columns: Vec<_> =
            results.symbols.iter().map(|s| s.location.range.start.character).collect();
        assert_eq!(columns, [2, 8]);
    }

    #[test]
    fn incoming_calls_converts_only_the_first_hundred_caller_groups() {
        let target = "semanticdb maven example lib example/Target#call().";
        let mut index = SymbolIndex::default();
        let mut target_def = definition("Target.java", "Target", 0, 2, 3);
        target_def.symbol = target.to_owned();
        target_def.kind = SymbolKind::Method;
        index.insert(target_def);
        let mut shard = scip::types::Index::new();
        for i in 0..=CALL_HIERARCHY_LIMIT {
            let path = format!("Caller{i}.java");
            let mut caller = definition(&path, &format!("Caller{i}"), 0, 2, 3);
            caller.symbol = format!("caller-{i}");
            caller.kind = SymbolKind::Method;
            caller.enclosing =
                Some(symbol_index::Range { start_line: 0, start_col: 0, end_line: 0, end_col: 10 });
            index.insert(caller);

            let mut doc = scip::types::Document::new();
            doc.relative_path = path;
            let mut occurrence = scip::types::Occurrence::new();
            occurrence.symbol = target.to_owned();
            occurrence.range = vec![0, 4, 5];
            doc.occurrences.push(occurrence);
            shard.documents.push(doc);
        }
        // A site for an already included caller appears after the excluded
        // group and must still be retained.
        let mut extra = scip::types::Document::new();
        extra.relative_path = "Caller0.java".to_owned();
        let mut occurrence = scip::types::Occurrence::new();
        occurrence.symbol = target.to_owned();
        occurrence.range = vec![0, 6, 7];
        extra.occurrences.push(occurrence);
        shard.documents.push(extra);
        assert!(index.add_shard(&shard.write_to_bytes().unwrap(), "fanout.scip"));

        let reads = Cell::new(0);
        let site = CallItemSite {
            symbol: target.to_owned(),
            path: "Target.java".to_owned(),
            range: symbol_index::Range { start_line: 0, start_col: 2, end_line: 0, end_col: 3 },
        };
        let calls = incoming_calls(&index, &site, &root(), ClientEncoding::Utf8, &|path| {
            assert_ne!(path, "Caller100.java", "excluded caller must not be converted");
            reads.set(reads.get() + 1);
            Some("é abcdefghij\n".to_owned())
        });
        assert_eq!(calls.len(), CALL_HIERARCHY_LIMIT);
        assert_eq!(calls[0].from_ranges.len(), 2);
        assert_eq!(calls[0].from_ranges[0].start.character, 5);
        assert_eq!(calls[0].from_ranges[1].start.character, 7);
        assert_eq!(reads.get(), CALL_HIERARCHY_LIMIT);
    }

    #[test]
    fn multisite_call_items_expand_their_own_bodies_and_references_include_both_sites() {
        let shared = "semanticdb maven example lib example/Shared#run().";
        let mut index = SymbolIndex::default();
        let mut shard = scip::types::Index::new();
        for (path, callee_name) in [("A.java", "First"), ("B.java", "Second")] {
            let mut caller = definition(path, "Shared", 0, 2, 8);
            caller.symbol = shared.to_owned();
            caller.kind = SymbolKind::Method;
            caller.enclosing =
                Some(symbol_index::Range { start_line: 0, start_col: 0, end_line: 2, end_col: 0 });
            index.insert(caller);
            let callee_symbol = format!("callee-{callee_name}");
            let mut callee = definition(&format!("{callee_name}.java"), callee_name, 0, 0, 5);
            callee.symbol = callee_symbol.clone();
            callee.kind = SymbolKind::Method;
            index.insert(callee);

            let mut doc = scip::types::Document::new();
            doc.relative_path = path.to_owned();
            let mut declared = scip::types::Occurrence::new();
            declared.symbol = shared.to_owned();
            declared.range = vec![0, 2, 8];
            declared.symbol_roles = scip::types::SymbolRole::Definition as i32;
            doc.occurrences.push(declared);
            let mut called = scip::types::Occurrence::new();
            called.symbol = callee_symbol;
            called.range = vec![1, 2, 8];
            doc.occurrences.push(called);
            shard.documents.push(doc);
        }
        assert!(index.add_shard(&shard.write_to_bytes().unwrap(), "shared.scip"));

        let first = prepare_call_hierarchy(
            &index,
            "A.java",
            LinePosition::new(0, 3),
            &root(),
            ClientEncoding::Utf16,
            &|_| None,
        )
        .unwrap();
        let second = prepare_call_hierarchy(
            &index,
            "B.java",
            LinePosition::new(0, 3),
            &root(),
            ClientEncoding::Utf16,
            &|_| None,
        )
        .unwrap();
        let first_site = call_item_site(&first).unwrap();
        let second_site = call_item_site(&second).unwrap();
        assert_eq!(first_site.path, "A.java");
        assert_eq!(second_site.path, "B.java");
        let first_calls =
            outgoing_calls(&index, &first_site, &root(), ClientEncoding::Utf16, &|_| None);
        let second_calls =
            outgoing_calls(&index, &second_site, &root(), ClientEncoding::Utf16, &|_| None);
        assert_eq!(first_calls.len(), 1);
        assert_eq!(second_calls.len(), 1);
        assert_eq!(first_calls[0].to.name, "First");
        assert_eq!(second_calls[0].to.name, "Second");

        let references = find_references(
            &index,
            "B.java",
            LinePosition::new(0, 3),
            true,
            &root(),
            ClientEncoding::Utf16,
            &|_| None,
        )
        .unwrap();
        assert_eq!(references.total, 2);
        assert_eq!(references.locations.len(), 2);
        let definitions = goto_definition(
            &index,
            "B.java",
            LinePosition::new(0, 3),
            &root(),
            ClientEncoding::Utf16,
            &|_| None,
        )
        .unwrap();
        assert_eq!(definitions.locations.len(), 2);
    }

    const PAY: &str = "semanticdb maven . . com/acme/pay/";

    /// A class whose implicit constructor shares the class-name range, plus a
    /// record-like type whose field and accessor collide.
    fn colocated_index(constructor_first: bool) -> SymbolIndex {
        let class = format!("{PAY}PaymentService#");
        let ctor = format!("{PAY}PaymentService#`<init>`().");
        let field = format!("{PAY}Receipt#amount.");
        let accessor = format!("{PAY}Receipt#amount().");
        let mut index = SymbolIndex::default();
        for (symbol, kind, name, line, start, end) in [
            (&class, SymbolKind::Class, "PaymentService", 0, 6, 20),
            (&ctor, SymbolKind::Constructor, "PaymentService", 0, 6, 20),
            (&field, SymbolKind::Field, "amount", 3, 4, 10),
            (&accessor, SymbolKind::Method, "amount", 3, 4, 10),
        ] {
            let mut d = definition("src/Defs.java", name, line, start, end);
            d.symbol = symbol.clone();
            d.kind = kind;
            d.signature = match kind {
                SymbolKind::Class => format!("public class {name}"),
                SymbolKind::Constructor => format!("{name}()"),
                _ => format!("int {name}"),
            };
            index.insert(d);
        }
        let mut shard = scip::types::Index::new();
        let mut defs = scip::types::Document::new();
        defs.relative_path = "src/Defs.java".to_owned();
        let mut declared: Vec<(&String, [i32; 3])> = vec![
            (&class, [0, 6, 20]),
            (&ctor, [0, 6, 20]),
            (&field, [3, 4, 10]),
            (&accessor, [3, 4, 10]),
        ];
        if constructor_first {
            declared.swap(0, 1);
        }
        for (symbol, range) in declared {
            let mut o = scip::types::Occurrence::new();
            o.symbol = symbol.clone();
            o.range = range.to_vec();
            o.symbol_roles = scip::types::SymbolRole::Definition as i32;
            defs.occurrences.push(o);
        }
        shard.documents.push(defs);
        let mut user = scip::types::Document::new();
        user.relative_path = "src/Use.java".to_owned();
        for (symbol, range) in [(&class, [2, 8, 22]), (&class, [4, 4, 18])] {
            let mut o = scip::types::Occurrence::new();
            o.symbol = symbol.clone();
            o.range = range.to_vec();
            user.occurrences.push(o);
        }
        shard.documents.push(user);
        assert!(index.add_shard(&shard.write_to_bytes().unwrap(), "pay.scip"));
        index
    }

    #[test]
    fn every_positional_handler_agrees_on_the_class_at_its_name() {
        for constructor_first in [false, true] {
            let index = colocated_index(constructor_first);
            let at = LinePosition::new(0, 10);
            let read =
                |_: &str| Some("public class PaymentService {}\n\n\n    int amount;\n".to_owned());
            let definitions =
                goto_definition(&index, "src/Defs.java", at, &root(), ClientEncoding::Utf16, &read)
                    .unwrap();
            assert_eq!(definitions.symbol, format!("{PAY}PaymentService#"));
            let references = find_references(
                &index,
                "src/Defs.java",
                at,
                true,
                &root(),
                ClientEncoding::Utf16,
                &read,
            )
            .unwrap();
            // The declaration plus the two uses of the class; the constructor
            // is a different symbol and contributes nothing here.
            assert_eq!(references.total, 3, "constructor_first={constructor_first}");
            let hovered = hover(&index, "src/Defs.java", at, ClientEncoding::Utf16, &read).unwrap();
            let lsp_types::HoverContents::Markup(markup) = hovered.contents else { panic!() };
            assert!(markup.value.contains("public class PaymentService"), "{}", markup.value);
            let item = prepare_call_hierarchy(
                &index,
                "src/Defs.java",
                at,
                &root(),
                ClientEncoding::Utf16,
                &read,
            );
            assert!(item.is_none_or(|i| i.name == "PaymentService"));
            assert!(
                ambiguous_candidates(&index, "src/Defs.java", at, ClientEncoding::Utf16, &read)
                    .is_none()
            );
        }
    }

    #[test]
    fn an_unrelated_collision_is_reported_not_guessed() {
        for constructor_first in [false, true] {
            let index = colocated_index(constructor_first);
            let at = LinePosition::new(3, 5);
            let read = |_: &str| None;
            let found =
                ambiguous_candidates(&index, "src/Defs.java", at, ClientEncoding::Utf16, &read)
                    .expect("field and accessor collide");
            let names: Vec<_> = found.iter().map(|c| (c.kind, c.name.as_str())).collect();
            assert_eq!(names.len(), 2);
            assert!(names.iter().all(|(_, n)| *n == "amount"));
            // No single symbol is chosen: hover, references and call hierarchy
            // decline, while definition offers every candidate's declaration.
            assert!(hover(&index, "src/Defs.java", at, ClientEncoding::Utf16, &read).is_none());
            assert!(
                find_references(
                    &index,
                    "src/Defs.java",
                    at,
                    true,
                    &root(),
                    ClientEncoding::Utf16,
                    &read
                )
                .is_none()
            );
            assert!(
                prepare_call_hierarchy(
                    &index,
                    "src/Defs.java",
                    at,
                    &root(),
                    ClientEncoding::Utf16,
                    &read
                )
                .is_none()
            );
            let definitions =
                goto_definition(&index, "src/Defs.java", at, &root(), ClientEncoding::Utf16, &read)
                    .unwrap();
            assert_eq!(definitions.locations.len(), 2);
            assert!(definitions.symbol.is_empty());
        }
    }
}
