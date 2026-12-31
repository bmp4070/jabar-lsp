//! Secondary access paths are local to a piece. IDs never refer to rows
//! in another generation or partition.
use super::*;
use crate::{Definition, StoredReference};
use serde::de::DeserializeOwned;
use std::collections::HashSet;

pub(super) const OUTLINE: u8 = 1;
pub(super) const REFERENCES: u8 = 2;
const IMPLEMENTORS: u8 = 3;
const NAMES: u8 = 0;
const PATHS: u8 = 4;

pub(super) struct Row<'a>(pub u8, pub &'a str, pub Vec<u8>);

#[derive(Default, Serialize, Deserialize)]
pub(super) struct Names {
    folded: String,
    paths: Vec<String>,
    // End byte offset, SQLite definition rowid, declaration ordinal, path id.
    sites: Vec<(u32, u32, u32, u32)>,
}

pub(super) type Catalog = OnceLock<Names>;

pub(super) fn rows<'a>(
    index: &'a SymbolIndex,
    symbols: &[&String],
    keys: &mut [(u8, &'a str)],
    segmented: bool,
    current: &impl Fn() -> bool,
) -> Result<Vec<Row<'a>>, Error> {
    let mut sites = Vec::new();
    for (i, symbol) in symbols.iter().enumerate() {
        for (j, d) in index.definition_sites(symbol).into_iter().enumerate() {
            sites.push((d, i + 1, j));
        }
    }
    sites.sort_unstable_by(|(a, ..), (b, ..)| {
        crate::RankedDefinition { rank: 0, definition: a }
            .cmp(&crate::RankedDefinition { rank: 0, definition: b })
            .then_with(|| a.range.start_line.cmp(&b.range.start_line))
            .then_with(|| a.range.start_col.cmp(&b.range.start_col))
    });
    let mut names = Names::default();
    let id = |n: usize| u32::try_from(n).map_err(|_| Error::InvalidFormat);
    let mut paths = rustc_hash::FxHashMap::default();
    for (d, row, site) in sites {
        names.folded.push_str(&d.name.to_lowercase());
        let path = *paths.entry(d.path.as_str()).or_insert_with(|| {
            names.paths.push(d.path.clone());
            names.paths.len() - 1
        });
        names.sites.push((id(names.folded.len())?, id(row)?, id(site)?, id(path)?));
    }
    let mut rows = vec![Row(NAMES, "", encode(&names)?)];
    if segmented {
        rows.push(Row(PATHS, "", encode(&index.reference_paths)?));
    }
    keys.sort_unstable();
    for (i, &(kind, key)) in keys.iter().enumerate() {
        if i.is_multiple_of(1000) && !current() {
            return Err(Error::Cancelled);
        }
        let payload = match kind {
            OUTLINE => encode(&index.definitions_in(key))?,
            IMPLEMENTORS => encode(&index.implementors(key))?,
            REFERENCES if segmented => encode(&index.references[key])?,
            REFERENCES => {
                let mut paths = Vec::new();
                let mut ids = rustc_hash::FxHashMap::default();
                let mut refs = index.references[key].clone();
                for r in &mut refs {
                    let path =
                        index.reference_paths.get(r.path as usize).ok_or(Error::InvalidFormat)?;
                    r.path = *ids.entry(r.path).or_insert_with(|| {
                        paths.push(path);
                        (paths.len() - 1) as u32
                    });
                }
                encode(&(paths, refs))?
            }
            _ => return Err(Error::InvalidFormat),
        };
        rows.push(Row(kind, key, payload));
    }
    Ok(rows)
}

pub(super) fn keys(index: &SymbolIndex) -> impl Iterator<Item = (u8, &str)> {
    index
        .by_path
        .keys()
        .map(|k| (OUTLINE, k.as_str()))
        .chain(index.references.keys().map(|k| (REFERENCES, k.as_str())))
        .chain(index.implementors.keys().map(|k| (IMPLEMENTORS, k.as_str())))
}

pub(super) fn decode<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, Error> {
    let raw;
    let bytes = if let Some(body) = bytes.strip_prefix(&[0xc1]) {
        let (size, _) =
            lz4_flex::block::uncompressed_size(body).map_err(|_| Error::InvalidFormat)?;
        if size > 1_000_000_000 {
            return Err(Error::InvalidFormat);
        }
        raw = lz4_flex::decompress_size_prepended(body).map_err(|_| Error::InvalidFormat)?;
        raw.as_slice()
    } else {
        bytes
    };
    rmp_serde::from_slice(bytes).map_err(|e| Error::Codec(e.to_string()))
}

pub(super) fn lookup<T: DeserializeOwned>(
    db: &Mutex<Connection>,
    kind: u8,
    key: &str,
) -> Result<Option<T>, Error> {
    let bytes: Option<Vec<u8>> = db
        .lock()
        .map_err(|_| Error::InvalidFormat)?
        .prepare_cached("SELECT payload FROM navigation WHERE kind=?1 AND key=?2")?
        .query_row(params![kind, key], |r| r.get(0))
        .optional()?;
    bytes.as_deref().map(decode).transpose()
}

impl DiskDefinitionIndex {
    fn parts(&self, key: &str) -> std::ops::Range<usize> {
        if self.segments.is_some() {
            0..self.db.len()
        } else {
            let i = bucket(key);
            i..i + 1
        }
    }

    pub(super) fn definitions(&self, symbol: &str) -> Result<Vec<Definition>, Error> {
        let mut result = Vec::new();
        for i in self.parts(symbol) {
            let bytes: Option<Vec<u8>> = self.db[i]
                .lock()
                .map_err(|_| Error::InvalidFormat)?
                .prepare_cached("SELECT payload FROM definitions WHERE symbol=?1")?
                .query_row([symbol], |r| r.get(0))
                .optional()?;
            if let Some(bytes) = bytes {
                result.extend(decode::<Vec<Definition>>(&bytes)?);
            }
        }
        if result.len() > 1 {
            let mut seen = HashSet::new();
            result.retain(|d| seen.insert((d.path.clone(), d.range)));
        }
        Ok(result)
    }

    pub fn outline(&self, path: &str) -> Result<Vec<Definition>, Error> {
        let mut result = Vec::new();
        for i in self.parts(path) {
            if let Some(defs) = lookup::<Vec<Definition>>(&self.db[i], OUTLINE, path)? {
                result.extend(defs);
            }
        }
        if self.segments.is_some() {
            let mut seen = HashSet::new();
            result.retain(|d| seen.insert((d.symbol.clone(), d.range)));
            result.sort_by_key(|d| (d.range.start_line, d.range.start_col));
        }
        Ok(result)
    }

    // Equal ranges are ordered by the first occurrence anywhere in the
    // corpus, including earlier runs that do not contain this file.
    fn first_seen(&self, symbol: &str) -> Result<(usize, u32), Error> {
        for (i, db) in self.db.iter().enumerate() {
            let ordinal: Option<u32> = db
                .lock()
                .map_err(|_| Error::InvalidFormat)?
                .prepare_cached(
                    "SELECT ordinal FROM definitions WHERE symbol=?1
                 UNION ALL SELECT ordinal FROM navigation WHERE kind=?2 AND key=?1 LIMIT 1",
                )?
                .query_row(params![symbol, REFERENCES], |r| r.get(0))
                .optional()?;
            if let Some(id) = ordinal {
                return Ok((i, id));
            }
        }
        Err(Error::InvalidFormat)
    }

    pub fn document_paths(&self) -> Result<Vec<String>, Error> {
        let mut paths = Vec::new();
        for db in &self.db {
            let db = db.lock().map_err(|_| Error::InvalidFormat)?;
            let mut stmt = db.prepare("SELECT path FROM files")?;
            for path in stmt.query_map([], |r| r.get(0))? {
                paths.push(path?);
            }
        }
        Ok(paths)
    }

    pub fn file_view(&self, path: &str) -> Result<SymbolIndex, Error> {
        let mut view = SymbolIndex::default();
        let mut occurrences = Vec::new();
        for i in self.parts(path) {
            let bytes: Option<Vec<u8>> = self.db[i]
                .lock()
                .map_err(|_| Error::InvalidFormat)?
                .prepare_cached("SELECT payload FROM files WHERE path=?1")?
                .query_row([path], |r| r.get(0))
                .optional()?;
            let Some(bytes) = bytes else {
                continue;
            };
            let file: PackedFile = decode(&bytes)?;
            let local: Vec<_> = file.symbols.iter().map(|s| view.intern_symbol(s)).collect();
            for mut occ in file.occurrences {
                occ.symbol = *local.get(occ.symbol as usize).ok_or(Error::InvalidFormat)?;
                occurrences.push(occ);
            }
        }
        if self.segments.is_some() {
            occurrences.sort_by_key(|o| {
                (o.range.start_line, o.range.start_col, o.range.end_line, o.range.end_col, o.symbol)
            });
            occurrences.dedup_by_key(|o| (o.range, o.symbol));
            let mut order = std::collections::HashMap::new();
            for group in occurrences.chunk_by_mut(|a, b| a.range == b.range).filter(|g| g.len() > 1)
            {
                for occ in group.iter() {
                    if let std::collections::hash_map::Entry::Vacant(e) = order.entry(occ.symbol) {
                        e.insert(self.first_seen(&view.symbol_names[occ.symbol as usize])?);
                    }
                }
                group.sort_by_key(|o| order[&o.symbol]);
            }
        }
        view.occurrences.insert(path.to_owned(), occurrences);
        Ok(view)
    }

    pub fn load_symbol(
        &self,
        view: &mut SymbolIndex,
        symbol: &str,
        query: Query,
    ) -> Result<(), Error> {
        for d in self.definitions(symbol)? {
            view.insert(d);
        }
        match query {
            Query::Declarations => {}
            Query::Implementations => {
                for i in self.parts(symbol) {
                    if let Some(defs) =
                        lookup::<Vec<Definition>>(&self.db[i], IMPLEMENTORS, symbol)?
                    {
                        for d in defs {
                            view.insert(d);
                        }
                    }
                }
            }
            Query::References => {
                let mut result = Vec::new();
                for i in self.parts(symbol) {
                    let db = &self.db[i];
                    let owned;
                    let (paths, refs) = if self.segments.is_some() {
                        let Some(refs) = lookup::<Vec<StoredReference>>(db, REFERENCES, symbol)?
                        else {
                            continue;
                        };
                        let cell = &self.paths[i];
                        if cell.get().is_none() {
                            let paths = lookup(db, PATHS, "")?.ok_or(Error::InvalidFormat)?;
                            let _ = cell.set(paths); // Another reader may have populated this piece.
                        }
                        (cell.get().ok_or(Error::InvalidFormat)?, refs)
                    } else {
                        let Some((paths, refs)) =
                            lookup::<(Vec<String>, Vec<StoredReference>)>(db, REFERENCES, symbol)?
                        else {
                            continue;
                        };
                        owned = paths;
                        (&owned, refs)
                    };
                    for mut r in refs {
                        let path = paths.get(r.path as usize).ok_or(Error::InvalidFormat)?;
                        r.path = view.intern_reference_path(path).ok_or(Error::InvalidFormat)?;
                        result.push(r);
                    }
                }
                SymbolIndex::deduplicate_references(&mut result);
                view.references.insert(symbol.to_owned(), result);
            }
        }
        Ok(())
    }

    pub fn incoming_page(
        &self,
        symbol: &str,
        path: &str,
        range: Range,
        page: std::ops::Range<usize>,
        include: impl FnMut(&str) -> bool,
    ) -> Result<Option<(Vec<crate::Caller>, usize)>, Error> {
        let mut view = SymbolIndex::default();
        self.load_symbol(&mut view, symbol, Query::References)?;
        if view.definition_site(symbol, path, range).is_none() {
            return Ok(None);
        }
        view.group_callers(symbol, page, include, |path| self.outline(path)).map(Some)
    }

    pub fn outgoing_view(
        &self,
        symbol: &str,
        path: &str,
        range: Range,
    ) -> Result<SymbolIndex, Error> {
        let mut view = self.file_view(path)?;
        for d in self.outline(path)? {
            view.insert(d);
        }
        if let Some(owner) = view.definition_site(symbol, path, range) {
            let targets: HashSet<String> = view
                .references_within_callable_site(owner)
                .into_iter()
                .map(|(s, _)| s.to_owned())
                .collect();
            for key in targets {
                // A local site need not be the canonical declaration.
                let defs = self.definitions(&key)?;
                if let Some(first) = defs.first() {
                    let canonical = (first.path.clone(), first.range);
                    for d in defs {
                        view.insert(d);
                    }
                    if let Some(&id) = view.by_path[&canonical.0].iter().find(|&&i| {
                        view.definitions[i].symbol == key
                            && view.definitions[i].range == canonical.1
                    }) {
                        let first = view.by_symbol[&key];
                        if first != id {
                            let others = view
                                .other_definition_sites
                                .get_mut(&key)
                                .ok_or(Error::InvalidFormat)?;
                            let pos =
                                others.iter().position(|&i| i == id).ok_or(Error::InvalidFormat)?;
                            others[pos] = first;
                            view.by_symbol.insert(key, id);
                        }
                    }
                }
            }
        }
        Ok(view)
    }

    fn candidate(&self, part: usize, (row, site): (u32, u32)) -> Result<Definition, Error> {
        let bytes: Vec<u8> = self.db[part]
            .lock()
            .map_err(|_| Error::InvalidFormat)?
            .prepare_cached("SELECT payload FROM definitions WHERE id=?1")?
            .query_row([row], |r| r.get(0))?;
        let mut defs: Vec<Definition> = decode(&bytes)?;
        if site as usize >= defs.len() {
            return Err(Error::InvalidFormat);
        }
        Ok(defs.swap_remove(site as usize))
    }

    /// Count all matches, then merge the ordered runs for each rank. Only
    /// the head of each run and the final winners need full declaration reads.
    pub fn search(
        &self,
        query: &str,
        limit: usize,
        shadowed: &[String],
    ) -> Result<(SymbolIndex, usize), Error> {
        let hidden: HashSet<_> = shadowed.iter().map(String::as_str).collect();
        self.search_filtered(query, limit, |path| !hidden.contains(path))
    }

    pub fn search_filtered(
        &self,
        query: &str,
        limit: usize,
        mut include: impl FnMut(&str) -> bool,
    ) -> Result<(SymbolIndex, usize), Error> {
        let mut view = SymbolIndex::default();
        if query.is_empty() {
            return Ok((view, 0));
        }
        let needle = query.to_lowercase();
        let mut ranks: [Vec<Vec<(u32, u32)>>; 3] =
            std::array::from_fn(|_| vec![Vec::new(); self.db.len()]);
        let mut total = 0usize;
        for (part, db) in self.db.iter().enumerate() {
            let cell = &self.names[part];
            if cell.get().is_none() {
                let names = lookup(db, NAMES, "")?.ok_or(Error::InvalidFormat)?;
                let _ = cell.set(names); // Another reader may have populated this piece.
            }
            let names = cell.get().ok_or(Error::InvalidFormat)?;

            let mut start = 0;

            for &(end, row, site, path) in &names.sites {
                let name = names.folded.get(start..end as usize).ok_or(Error::InvalidFormat)?;
                start = end as usize;
                if !name.contains(&needle) {
                    continue;
                }
                if self
                    .segments
                    .as_ref()
                    .is_some_and(|s| s.duplicates[part].binary_search(&(row, site)).is_ok())
                {
                    continue;
                }
                let path = names.paths.get(path as usize).ok_or(Error::InvalidFormat)?;
                if !include(path) {
                    continue;
                }
                total += 1;
                let run = &mut ranks[crate::rank(name, &needle) as usize][part];
                if run.len() < limit {
                    run.push((row, site));
                }
            }
        }
        for runs in ranks {
            if view.definition_count() >= limit.min(total) {
                break;
            }
            let mut heads = Vec::new();
            for (part, run) in runs.into_iter().enumerate() {
                let mut remaining = run.into_iter();
                if let Some(id) = remaining.next() {
                    heads.push((part, self.candidate(part, id)?, remaining));
                }
            }
            while view.definition_count() < limit.min(total) && !heads.is_empty() {
                let best = heads
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, (_, d, _))| crate::RankedDefinition { rank: 0, definition: d })
                    .map(|(i, _)| i)
                    .ok_or(Error::InvalidFormat)?;
                let (part, d, mut remaining) = heads.swap_remove(best);
                view.insert(d);
                if let Some(id) = remaining.next() {
                    heads.push((part, self.candidate(part, id)?, remaining));
                }
            }
        }
        Ok((view, total))
    }
}

#[derive(Clone, Copy)]
pub enum Query {
    Declarations,
    References,
    Implementations,
}
