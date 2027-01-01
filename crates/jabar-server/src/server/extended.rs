use super::*;
use crate::analysis::{
    BackendKind, CoverageState, Freshness, QueryResult, QueryStatus, Requirements, ResolutionKind,
};
use serde_json::{Value, json};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Options {
    operation: Operation,
    limit: Option<usize>,
    cursor: Option<String>,
    #[serde(flatten)]
    requirements: Requirements,
}

#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Operation {
    Symbol,
    Outline,
    Definition,
    Hover,
    Implementation,
    References,
    Callers,
    Callees,
}

impl Operation {
    fn syntax(self) -> bool {
        matches!(self, Self::Symbol | Self::Outline)
    }
    fn semantic(self) -> Option<&'static str> {
        match self {
            Self::Definition => Some("definition"),
            Self::References => Some("references"),
            Self::Hover => Some("hover"),
            _ => None,
        }
    }
}

struct Page {
    key: u64,
    reference_key: u64,
    offset: usize,
    limit: usize,
    reference: Option<ReferenceCursor>,
    continuation: bool,
}

impl Page {
    fn parse(
        keys: &RandomState,
        generation: &str,
        params: &mut Value,
        options: &Options,
    ) -> Result<Option<Self>, RequestError> {
        let limit = options.limit.unwrap_or(100);
        if !(1..=handlers::REFERENCE_LIMIT).contains(&limit) {
            return Err(RequestError::new(
                ErrorCode::InvalidParams,
                "limit must be between 1 and 5000".into(),
            ));
        }
        let map = params.as_object_mut().ok_or_else(|| {
            RequestError::new(ErrorCode::InvalidParams, "expected query object".into())
        })?;
        map.remove("cursor");
        map.remove("limit");
        let query = params.to_string();
        let key = keys.hash_one((generation, &query));
        // Tagged SCIP cursors carry their own source fingerprint. Other
        // backends page by offset and still require the full generation.
        let reference_key = keys.hash_one(&query);
        let mut page = Self {
            key,
            reference_key,
            offset: 0,
            limit,
            reference: None,
            continuation: options.cursor.is_some(),
        };
        if let Some(token) = options.cursor.as_deref() {
            let (base, tag) = token.split_once(':').map_or((token, None), |(s, t)| (s, Some(t)));
            let key = tag.map_or(key, |tag| keys.hash_one((reference_key, tag)));
            let Some(offset) = parse_cursor(keys, key, base) else { return Ok(None) };
            if offset.checked_add(limit).is_none() {
                return Ok(None);
            }
            page.offset = offset;
            if let Some(tag) = tag {
                page.reference = Some(ReferenceCursor { ordinal: offset, tag: tag.into() });
            }
        }
        Ok(Some(page))
    }

    fn range(&self) -> std::ops::Range<usize> {
        self.offset..self.offset + self.limit
    }

    fn set(
        &self,
        answer: &mut QueryResult,
        keys: &RandomState,
        value: Value,
        count: Option<usize>,
        already_paged: bool,
    ) {
        let items = match value {
            Value::Null => vec![],
            Value::Array(rows) => rows,
            other => vec![other],
        };
        let total = count.unwrap_or(items.len());
        let skip = if already_paged { 0 } else { self.offset };
        answer.results = items.into_iter().skip(skip).take(self.limit).collect();
        answer.total = Some(total);
        if self.offset + self.limit < total {
            answer.next_cursor = Some(cursor(keys, self.key, self.offset + self.limit));
        }
    }
}

fn cursor(keys: &RandomState, key: u64, offset: usize) -> String {
    format!("{offset}.{:016x}", keys.hash_one((key, offset)))
}

fn parse_cursor(keys: &RandomState, key: u64, token: &str) -> Option<usize> {
    let offset = token.split_once('.')?.0.parse().ok()?;
    (cursor(keys, key, offset) == token).then_some(offset)
}

fn kind_label(kind: symbol_index::SymbolKind) -> &'static str {
    use symbol_index::SymbolKind as K;
    match kind {
        K::Class => "class",
        K::Interface => "interface",
        K::Enum => "enum",
        K::Method => "method",
        K::Constructor => "constructor",
        K::Field => "field",
        K::Other => "other",
    }
}

fn expired() -> Value {
    json!({"status":"cursor_expired","retryable":true,"message":"The query or index changed. Restart without a cursor."})
}

impl QueryContext<'_> {
    pub(super) fn coverage_report(&self, params: Value) -> Result<Value, RequestError> {
        let mut report = json!({"source":self.state.source.as_ref().map(SourceIndex::progress),"build":self.state.coverage.as_deref(),
            "scip":{"state":"unknown","shards":self.state.index_shards.as_deref().map(Vec::len),"shardsVerified":self.state.shards_verified,"targets":self.state.config.index.targets},
            "staleDocuments":self.state.external_stale.lock().unwrap().len()+self.session.stale_documents.len()});
        #[cfg(feature = "native-semantic")]
        if let Some(snapshot) =
            self.state.source.as_ref().and_then(|s| s.semantic.lock().unwrap().clone())
        {
            report["nativeSemantic"] = json!({"state":"partial","analysed":snapshot.files().len()});
        }
        let Some(build) = &self.state.coverage else { return Ok(report) };
        if params["tests"] == true {
            report["build"] = Value::Null;
            report["warning"] = json!("The build report does not classify test targets");
            return Ok(report);
        }
        let target = params["target"].as_str();
        let include = |label: &str| {
            target.is_none_or(|pattern| {
                pattern == label
                    || pattern.strip_suffix("...").is_some_and(|prefix| label.starts_with(prefix))
            })
        };
        let mut entries = std::collections::BTreeMap::new();
        if params["failed"] != true && params["unindexed"] != true {
            for (label, paths) in &build.outputs {
                if include(label) {
                    entries
                        .insert(label, json!({"target":label,"outputs":paths,"state":"produced"}));
                }
            }
        }
        if params["failed"] != true {
            for label in &build.skipped {
                if include(label) {
                    entries.insert(label, json!({"target":label,"state":"skipped"}));
                }
            }
        }
        for label in &build.failed {
            if include(label) {
                entries.insert(label, json!({"target":label,"state":"failed"}));
            }
        }
        if params.as_object().is_some_and(|m| !m.is_empty()) {
            let limit = params["limit"].as_u64().unwrap_or(100) as usize;
            if !(1..=5000).contains(&limit) {
                return Err(RequestError::new(ErrorCode::InvalidParams, "invalid limit".into()));
            }
            let key = self.state.reference_cursor_keys.hash_one((
                self.query_generation(),
                target,
                params["failed"] == true,
                params["unindexed"] == true,
            ));
            let offset = match params["cursor"].as_str() {
                Some(token) => match parse_cursor(&self.state.reference_cursor_keys, key, token) {
                    Some(n) => n,
                    None => return Ok(expired()),
                },
                None => 0,
            };
            let total = entries.len();
            let results = entries.into_values().skip(offset).take(limit).collect::<Vec<_>>();
            let end = offset + results.len();
            report["build"] = Value::Null;
            report["total"] = json!(total);
            report["returned"] = json!(results.len());
            report["truncated"] = json!(end < total);
            report["results"] = json!(results);
            report["nextCursor"] =
                json!((end < total).then(|| cursor(&self.state.reference_cursor_keys, key, end)));
        }
        Ok(report)
    }

    fn query_generation(&self) -> String {
        let mut overlays: Vec<_> = self
            .session
            .documents
            .iter()
            .map(|(path, doc)| (path.to_string(), doc.version, &doc.text))
            .collect();
        overlays.sort_unstable();
        let revision = self.state.source.as_ref().map(|s| s.progress().revision);
        let key = self.state.reference_cursor_keys.hash_one((
            self.epoch,
            revision,
            overlays,
            self.session.encoding == PositionEncoding::Utf8,
        ));
        format!("{key:016x}")
    }

    pub(super) fn extended(&mut self, mut params: Value) -> Result<Value, RequestError> {
        let options: Options = serde_json::from_value(params.clone())?;
        let generation = self.query_generation();
        let Some(page) =
            Page::parse(&self.state.reference_cursor_keys, &generation, &mut params, &options)?
        else {
            return Ok(expired());
        };
        let mut answer = QueryResult::new(generation);
        match self.route(options.operation, params, &page, &mut answer) {
            Err(err) if matches!(err.code, ErrorCode::ContentModified) && page.continuation => {
                return Ok(expired());
            }
            Err(err) if matches!(err.code, ErrorCode::ContentModified) => {
                answer.status = QueryStatus::Stale;
                answer.freshness = Freshness::Stale;
                answer.warnings.push(err.message);
            }
            result => result?,
        }
        if page.continuation
            && page.reference.is_none()
            && answer.generation != self.query_generation()
        {
            return Ok(expired());
        }
        answer.returned = answer.results.len();
        answer.truncated = answer.next_cursor.is_some();
        if answer.status == QueryStatus::Unresolved
            && answer.resolution != ResolutionKind::Unresolved
        {
            answer.status = if answer.results.is_empty() {
                QueryStatus::NoMatch
            } else {
                QueryStatus::Resolved
            };
        }
        self.record_provenance(&mut answer);
        answer.enforce(options.requirements);
        Ok(serde_json::to_value(answer)?)
    }

    fn route(
        &mut self,
        op: Operation,
        params: Value,
        page: &Page,
        answer: &mut QueryResult,
    ) -> Result<(), RequestError> {
        if !(self.state.has_index() || op == Operation::Outline && self.state.direct_outline()) {
            answer.status = if self.state.startup.loading() {
                QueryStatus::IndexLoading
            } else {
                QueryStatus::IndexUnavailable
            };
            return Ok(());
        }
        if self.report_ambiguity(op, &params, answer)? {
            return Ok(());
        }
        if let Some(operation) = op.semantic()
            && self.try_semantic(operation, &params, page, answer)?
        {
            if page.reference.is_some() {
                return Err(RequestError::new(
                    ErrorCode::ContentModified,
                    "reference backend changed".into(),
                ));
            }
            return Ok(());
        }
        let compiler = self.state.has_compiler();
        if !compiler && !op.syntax() {
            answer.status = QueryStatus::Unsupported;
            answer.warnings.push("This operation requires a semantic backend".into());
            return Ok(());
        }
        if op.syntax() {
            self.declarations(op, params, page, answer)?;
        } else {
            self.compiler_query(op, params, page, answer)?;
        }
        if answer.backends.contains(&BackendKind::Scip)
            && self.state.coverage.as_ref().is_some_and(|c| c.state == "partial")
        {
            answer.coverage.state = CoverageState::Partial;
            answer.warnings.push("The last recorded Bazel build was partial".into());
        }
        Ok(())
    }

    /// Answers `ambiguous` when several symbols occupy the requested range.
    ///
    /// Positional queries otherwise return an empty answer for such a position,
    /// which reads as "no match". Only compiler-indexed symbols can compete
    /// like this, so nothing is probed without one.
    fn report_ambiguity(
        &self,
        op: Operation,
        params: &Value,
        answer: &mut QueryResult,
    ) -> Result<bool, RequestError> {
        let positional = matches!(
            op,
            Operation::Definition
                | Operation::Hover
                | Operation::Implementation
                | Operation::References
                | Operation::Callers
                | Operation::Callees
        );
        if !positional || params.get("position").is_none() || !self.state.has_compiler() {
            return Ok(false);
        }
        let Ok(doc) =
            serde_json::from_value::<lsp_types::TextDocumentPositionParams>(params.clone())
        else {
            return Ok(false);
        };
        let Some((root, relative)) = self.resolve_query(&doc.text_document.uri) else {
            return Ok(false);
        };
        // A changed file is reported by the ordinary path as stale; resolving
        // its old coordinates here would only add a second, misleading answer.
        if !self.current_location(&doc.text_document.uri) {
            return Ok(false);
        }
        let position =
            crate::line_index::LinePosition::new(doc.position.line, doc.position.character);
        let read = file_reader(&self.session.documents, root);
        let view = self.position_view(
            &relative,
            position,
            &read,
            symbol_index::disk::Query::Declarations,
        )?;
        let Some(found) = handlers::ambiguous_candidates(
            &view,
            &relative,
            position,
            self.session.encoding,
            &read,
        ) else {
            return Ok(false);
        };
        answer.status = QueryStatus::Ambiguous;
        answer.backends.push(BackendKind::Scip);
        answer.resolution = ResolutionKind::CompilerIndexed;
        answer.candidates = found
            .into_iter()
            .map(|c| crate::analysis::Candidate { kind: kind_label(c.kind), name: c.name })
            .collect();
        answer.warnings.push("Multiple symbols occupy the requested source range".into());
        Ok(true)
    }

    /// Reports the source provenance this request established and lets only
    /// compiler-verified evidence raise freshness.
    fn record_provenance(&self, answer: &mut QueryResult) {
        let summary = self.provenance.request_summary();
        let compiler = answer.resolution == ResolutionKind::CompilerIndexed;
        // Nothing consulted is vacuously verified only when nothing was
        // returned AND every shard that could have held a match has an
        // accepted manifest; otherwise "nothing found" may itself be the part
        // the compiler never vouched for. A non-empty answer must name the
        // files it relies on.
        let report =
            summary.report(answer.results.is_empty() && self.state.observations.fully_manifested());
        if compiler
            && report.compiler_input_verified
            && summary.total() > 0
            && answer.freshness == Freshness::Unknown
        {
            answer.freshness = Freshness::Current;
        }
        if summary.compiler_input_mismatch > 0 {
            answer.warnings.push("Source content differs from the compiler input".into());
        }
        if summary.any_known_stale() {
            answer.warnings.push(
                "Some source files changed since the compiler indexed them; results from them are not current".into(),
            );
        }
        if answer.backends.contains(&BackendKind::Scip) && !report.compiler_input_verified {
            answer
                .warnings
                .push("Compiler target coverage and source provenance are unverified".into());
        }
        if compiler && !report.compiler_input_verified && !summary.any_known_stale() {
            answer.warnings.push(
                "Compiler input provenance is unverified; the index may not describe the current source".into(),
            );
        }
        if compiler || summary.total() > 0 {
            answer.provenance = Some(report);
        }
    }

    fn declarations(
        &mut self,
        op: Operation,
        params: Value,
        page: &Page,
        answer: &mut QueryResult,
    ) -> Result<(), RequestError> {
        let progress = self.state.source.as_ref().map(SourceIndex::progress);
        let (rows, total, source_count) = if op == Operation::Symbol {
            let results = self.workspace_symbol(params, page.range().end)?;
            let count = results.source_count.saturating_sub(page.offset).min(page.limit);
            (serde_json::to_value(results.symbols)?, Some(results.total), count)
        } else {
            let doc: lsp_types::DocumentSymbolParams = serde_json::from_value(params.clone())?;
            if !self.outline_available(&doc.text_document.uri) {
                answer.status = QueryStatus::FileNotIndexed;
                return Ok(());
            }
            let (rows, source) = self.document_symbols(params)?;
            (rows, None, if source { page.limit } else { 0 })
        };
        page.set(answer, &self.state.reference_cursor_keys, rows, total, false);
        self.declaration_evidence(answer, source_count);
        if self.state.startup.loading() && !self.state.has_compiler() {
            answer
                .warnings
                .push("Compiler index is loading. Showing source declarations only".into());
        }
        if op == Operation::Symbol
            && let Some(progress) = progress
        {
            if progress.error.is_some() || progress.scanning {
                answer.freshness = Freshness::Checking;
                answer.coverage.state = CoverageState::Partial;
                if progress.error.is_some() {
                    answer
                        .warnings
                        .push("Source discovery failed. Results may be incomplete".into());
                } else if progress.initial_scan_complete {
                    answer.warnings.push("Source reconciliation is in progress".into());
                } else {
                    answer.warnings.push("Source discovery is in progress".into());
                }
            }
            if !progress.initial_scan_complete && answer.results.is_empty() {
                answer.status = if progress.scanning {
                    QueryStatus::IndexLoading
                } else {
                    QueryStatus::IndexUnavailable
                };
            }
        }
        Ok(())
    }

    fn outline_available(&self, uri: &lsp_types::Url) -> bool {
        let Some((root, path)) = self.resolve_outline(uri) else { return false };
        self.session.documents.is_open(&VfsPath::Real(root.join(&path)))
            || self.state.observations.contains(&path)
            || paths::workspace::checked_path(Path::new(root.as_str()), Path::new(&path))
                .ok()
                .and_then(|file| file.metadata().ok())
                .is_some_and(|m| m.is_file() && m.len() <= paths::workspace::MAX_SOURCE_BYTES)
    }

    fn declaration_evidence(&self, answer: &mut QueryResult, source_count: usize) {
        for (i, row) in answer.results.iter_mut().enumerate() {
            let (backend, resolution) = if i < source_count {
                (BackendKind::NativeSyntax, ResolutionKind::SyntacticDeclaration)
            } else {
                (BackendKind::Scip, ResolutionKind::CompilerIndexed)
            };
            row["backend"] = json!(backend);
            row["resolution"] = json!(resolution);
        }
        let compiler = self.state.has_compiler();
        if compiler
            && (source_count < answer.results.len()
                || (source_count == 0 && answer.results.is_empty()))
        {
            answer.backends.push(BackendKind::Scip);
            answer.resolution = ResolutionKind::CompilerIndexed;
        }
        if !compiler || source_count > 0 {
            answer.backends.push(BackendKind::NativeSyntax);
            answer.resolution = ResolutionKind::SyntacticDeclaration;
            answer.coverage.state = CoverageState::Partial;
            answer.coverage.scope = "source_declarations";
            if !compiler && !answer.results.is_empty() {
                answer.freshness = Freshness::Current;
            }
        }
    }

    fn compiler_query(
        &mut self,
        op: Operation,
        params: Value,
        page: &Page,
        answer: &mut QueryResult,
    ) -> Result<(), RequestError> {
        answer.backends.push(BackendKind::Scip);
        match op {
            Operation::References => self.references(params, page, answer)?,
            Operation::Callers | Operation::Callees => self.calls(op, params, page, answer)?,
            Operation::Definition | Operation::Implementation | Operation::Hover => {
                let rows = match op {
                    Operation::Definition => self.goto_definition(params)?,
                    Operation::Implementation => self.goto_implementation(params)?,
                    _ => self.hover(params)?,
                };
                if !rows.is_null() && rows != json!([]) {
                    page.set(answer, &self.state.reference_cursor_keys, rows, None, false);
                }
            }
            _ => unreachable!("declarations handled separately"),
        }
        if answer.total.is_some() {
            answer.resolution = ResolutionKind::CompilerIndexed;
        }
        Ok(())
    }

    fn references(
        &mut self,
        mut params: Value,
        page: &Page,
        answer: &mut QueryResult,
    ) -> Result<(), RequestError> {
        if page.continuation && page.reference.is_none() {
            return Err(RequestError::new(
                ErrorCode::ContentModified,
                "reference cursor expired".into(),
            ));
        }
        params["limit"] = json!(page.limit);
        if let Some(token) = &page.reference {
            params["cursor"] = json!(token)
        }
        let (mut response, fingerprint) = self.find_references(params, true)?;
        let Some(symbol) = response["symbol"].as_str().filter(|s| !s.is_empty()) else {
            return Ok(());
        };
        answer.symbol = Some(symbol.to_owned());
        // The CLI also compares generations when collecting pages with --all.
        if page.continuation || !response["nextCursor"].is_null() {
            let generation = self.state.reference_cursor_keys.hash_one((
                page.reference_key,
                symbol,
                fingerprint,
            ));
            answer.generation = format!("{generation:016x}");
        }
        answer.stale_results_suppressed =
            response["staleResultsSuppressed"].as_u64().unwrap_or_default() as usize;
        answer.total = response["total"].as_u64().map(|n| n as usize);
        answer.results = serde_json::from_value(response["locations"].take())?;
        if !response["nextCursor"].is_null() {
            let token: ReferenceCursor = serde_json::from_value(response["nextCursor"].take())?;
            answer.next_cursor = Some(format!(
                "{}:{}",
                cursor(
                    &self.state.reference_cursor_keys,
                    self.state.reference_cursor_keys.hash_one((page.reference_key, &token.tag)),
                    token.ordinal
                ),
                token.tag
            ));
        }
        if answer.stale_results_suppressed > 0 {
            answer.coverage.state = CoverageState::Partial;
            answer.warnings.push("Changed files were excluded from compiler results".into());
            if answer.results.is_empty() {
                answer.status = QueryStatus::Stale;
            }
        }
        Ok(())
    }

    fn calls(
        &mut self,
        op: Operation,
        params: Value,
        page: &Page,
        answer: &mut QueryResult,
    ) -> Result<(), RequestError> {
        let item = match params.get("item") {
            Some(item) => item.clone(),
            None => {
                let items = self.prepare_call_hierarchy(params)?;
                let Some(item) = items.get(0) else { return Ok(()) };
                item.clone()
            }
        };
        let direction = if op == Operation::Callers {
            CallDirection::Incoming
        } else {
            CallDirection::Outgoing
        };
        let (rows, total) = self.call_hierarchy(json!({"item":item}), direction, page.range())?;
        page.set(answer, &self.state.reference_cursor_keys, rows, Some(total), true);
        Ok(())
    }

    #[cfg(not(feature = "native-semantic"))]
    fn try_semantic(
        &self,
        _: &str,
        _: &Value,
        _: &Page,
        _: &mut QueryResult,
    ) -> Result<bool, RequestError> {
        Ok(false)
    }

    #[cfg(feature = "native-semantic")]
    fn try_semantic(
        &self,
        operation: &str,
        params: &Value,
        page: &Page,
        answer: &mut QueryResult,
    ) -> Result<bool, RequestError> {
        if !self.prefer_native() {
            return Ok(false);
        }
        let native = match self.native_answer(params, operation) {
            Ok(Some(native)) => native,
            Ok(None) => return Ok(false),
            Err(err)
                if matches!(err.code, ErrorCode::ContentModified | ErrorCode::RequestFailed) =>
            {
                answer.status = QueryStatus::IndexLoading;
                answer.freshness = Freshness::Checking;
                answer.warnings.push(err.message);
                return Ok(true);
            }
            Err(err) => return Err(err),
        };
        answer.backends.push(BackendKind::NativeSemantic);
        answer.coverage.state = CoverageState::Partial;
        answer.coverage.scope = "native_workspace";
        answer.freshness = Freshness::Current;
        answer.warnings.push(format!(
            "{} analyzed files, {} diagnostics, system libraries disabled",
            native.files, native.diagnostics
        ));
        if native.resolved {
            answer.resolution = ResolutionKind::NativeResolved;
            page.set(answer, &self.state.reference_cursor_keys, native.value, None, false);
        }
        Ok(true)
    }

    #[cfg(feature = "native-semantic")]
    fn prefer_native(&self) -> bool {
        if self.state.config.index.native.semantic_engine.as_deref() != Some("ristretto") {
            return false;
        }
        let Some(source) = &self.state.source else { return false };
        if !self.state.has_compiler() {
            return true;
        }
        if !self.session.stale_documents.is_empty() {
            return true;
        }
        let Some(root) = &self.state.workspace_root else { return false };
        let snapshot = source.semantic.lock().unwrap().clone();
        snapshot.is_some_and(|s| {
            s.files().iter().any(|file| {
                let path = file.path().to_string_lossy();
                !self.state.observations.contains(&path)
                    || self.provenance.stale_unrecorded(Path::new(root.as_str()), &path)
            })
        })
    }
}
