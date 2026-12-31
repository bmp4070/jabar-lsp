use super::*;
use symbol_index::Definition;

struct CompilerMatches {
    stale: FxHashSet<String>,
    disk: Option<(SymbolIndex, usize)>,
}

impl QueryContext<'_> {
    pub(super) fn workspace_symbol(
        &mut self,
        params: serde_json::Value,
        limit: usize,
    ) -> Result<handlers::SearchResults, RequestError> {
        let params: lsp_types::WorkspaceSymbolParams = serde_json::from_value(params)?;
        let telemetry = Arc::clone(&self.state.telemetry);
        let mut guard = telemetry.start(telemetry::Op::WorkspaceSymbol);
        guard.at_revision(self.revision);
        let Some(root) = self.state.workspace_root.clone().filter(|_| self.state.has_index())
        else {
            guard.finish(handlers::index_unavailable_outcome());
            return Err(self.state.index_not_ready());
        };
        let query = &params.query;
        let (mut live, mut hidden) = self.overlay_declarations(&root);
        let native_count = self.merge_native(&root, query, limit, &mut hidden, &mut live)?;
        let CompilerMatches { stale, disk } =
            self.compiler_matches(&root, query, limit, &hidden)?;
        self.replace_changed(&root, &stale, &hidden, &mut live);
        hidden.extend(stale);
        let hidden: Vec<_> = hidden.into_iter().collect();
        let empty = SymbolIndex::default();
        let index =
            disk.as_ref().map(|(view, _)| view).or(self.state.index.as_deref()).unwrap_or(&empty);
        let mut results = handlers::search_page(
            index,
            &live,
            &hidden,
            query,
            &root,
            self.session.encoding,
            file_reader(&self.session.documents, &root),
            limit,
        );
        results.total += native_count;
        if let Some((view, total)) = disk {
            results.total += total - view.definition_count()
        }
        guard.finish(results.outcome());
        Ok(results)
    }

    fn overlay_declarations(&mut self, root: &AbsPath) -> (Vec<Definition>, FxHashSet<String>) {
        let mut hidden = FxHashSet::default();
        let mut live = Vec::new();
        for (path, doc) in self.session.documents.iter() {
            let Some(relative) = path.as_real().and_then(|abs| abs.strip_prefix(root)) else {
                continue;
            };
            hidden.insert(relative.as_str().to_owned());
            live.extend(self.overlay.parse(relative.as_str(), &doc.text));
        }
        for path in &self.session.stale_documents {
            let Some(relative) = path.as_real().and_then(|abs| abs.strip_prefix(root)) else {
                continue;
            };
            if hidden.insert(relative.as_str().to_owned())
                && let Some(text) =
                    paths::workspace::source(Path::new(root.as_str()), relative.as_str())
            {
                live.extend(self.overlay.parse(relative.as_str(), &text));
            }
        }
        live.sort_by(|a, b| {
            a.path
                .cmp(&b.path)
                .then(a.range.start_line.cmp(&b.range.start_line))
                .then(a.range.start_col.cmp(&b.range.start_col))
        });
        (live, hidden)
    }

    fn merge_native(
        &self,
        root: &AbsPath,
        query: &str,
        limit: usize,
        hidden: &mut FxHashSet<String>,
        live: &mut Vec<Definition>,
    ) -> Result<usize, RequestError> {
        let Some(source) = &self.state.source else { return Ok(0) };
        let mut checked = rustc_hash::FxHashMap::default();
        let root = Path::new(root.as_str());
        let (defs, total) = source
            .search(query, limit, |db, path| {
                if hidden.contains(path) {
                    return false;
                }
                if let Some(&accepted) = checked.get(path) {
                    return accepted;
                }
                let accepted = (!self.state.observations.contains(path)
                    || self.state.observations.stale(root, path))
                    && source.matches_disk(db, root, path);
                checked.insert(path.to_owned(), accepted);
                accepted
            })
            .map_err(|err| RequestError::new(ErrorCode::RequestFailed, err.to_string()))?;
        // Ownership is per file, including matches beyond this page.
        hidden.extend(checked.into_iter().filter_map(|(path, accepted)| accepted.then_some(path)));
        let extra = total.saturating_sub(defs.len());
        live.extend(defs);
        Ok(extra)
    }

    fn compiler_matches(
        &mut self,
        root: &AbsPath,
        query: &str,
        limit: usize,
        hidden: &FxHashSet<String>,
    ) -> Result<CompilerMatches, RequestError> {
        let mut stale = FxHashSet::default();
        let mut checked = FxHashSet::default();
        let mut verify = |path: &str| {
            if checked.insert(path.to_owned())
                && self.state.observations.stale(Path::new(root.as_str()), path)
            {
                stale.insert(path.to_owned());
            }
            !stale.contains(path) && !hidden.contains(path)
        };
        if let Some(index) = &self.state.index {
            index.search_limited(query, 0, |def| verify(&def.path));
        }
        let disk = self
            .state
            .sqlite
            .as_ref()
            .map(|hit| hit.index.search_filtered(query, limit, verify))
            .transpose()?;
        let mut external = self.state.external_stale.lock().unwrap();
        external.retain(|path| !checked.contains(path));
        external.extend(stale.iter().cloned());
        Ok(CompilerMatches { stale, disk })
    }

    fn replace_changed(
        &mut self,
        root: &AbsPath,
        stale: &FxHashSet<String>,
        hidden: &FxHashSet<String>,
        live: &mut Vec<Definition>,
    ) {
        if self.state.source.is_none() {
            return;
        }
        let mut pending: Vec<_> = stale.difference(hidden).collect();
        pending.sort_unstable();
        for path in pending.into_iter().take(32) {
            if let Some(text) = paths::workspace::source(Path::new(root.as_str()), path) {
                live.extend(self.overlay.parse(path, &text));
            }
        }
    }
}
