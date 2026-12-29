//! Experimental, bounded source-only semantic workspace. The index worker owns
//! the mutable compiler. Requests borrow immutable snapshots.
use crate::line_index::{LineIndex, LinePosition, PositionEncoding};
use anyhow::Result;
use lsp_types::{Location, Position, Range, Url};
use ristretto_compiler::{Analysis, CompilerOptions, MemoryFileSystem, Span, Workspace};
use std::{
    path::Path,
    sync::{Arc, Mutex},
};

const MAX_FILES: usize = 512;
const MAX_BYTES: usize = 4 * 1024 * 1024;

pub type Snapshot = Arc<Mutex<Option<Arc<Analysis>>>>;

pub struct Engine {
    workspace: Workspace,
    revision: Option<i64>,
    snapshot: Snapshot,
}

impl Engine {
    pub fn new(snapshot: Snapshot) -> Result<Self> {
        let options = CompilerOptions {
            no_system: true,
            use_default_class_path: false,
            ..Default::default()
        };
        Ok(Self {
            workspace: Workspace::new(options, Arc::new(MemoryFileSystem::new()))?,
            revision: None,
            snapshot,
        })
    }

    pub fn update(&mut self, root: &Path, db: &rusqlite::Connection, revision: i64) -> Result<()> {
        if self.revision == Some(revision) {
            return Ok(());
        }
        let mut stmt = db.prepare("SELECT path FROM files ORDER BY path LIMIT ?")?;
        let mut rows = stmt.query([MAX_FILES as i64])?;
        let mut bytes = 0;
        let mut removed: std::collections::HashSet<_> =
            self.workspace.file_paths().into_iter().collect();
        while let Some(row) = rows.next()? {
            let path = row.get::<_, String>(0)?;
            let Ok(contents) = paths::workspace::read(root, &path, (MAX_BYTES - bytes) as u64)
            else {
                continue;
            };
            let Ok(text) = String::from_utf8(contents) else { continue };
            bytes += text.len();
            removed.remove(Path::new(&path));
            self.workspace.set_file(path, text);
        }
        for path in removed {
            self.workspace.remove_file(&path);
        }
        *self.snapshot.lock().unwrap() = Some(Arc::new(self.workspace.analysis()));
        self.revision = Some(revision);
        Ok(())
    }
}

pub struct Answer {
    pub value: serde_json::Value,
    pub resolved: bool,
    pub diagnostics: usize,
    pub files: usize,
}

pub fn query(
    analysis: &Analysis,
    root: &Path,
    path: &str,
    position: Position,
    encoding: PositionEncoding,
    operation: &str,
    include_declaration: bool,
) -> Option<Answer> {
    let id = analysis.file_id(Path::new(path))?;
    let source = analysis.file(id)?;
    let offset = LineIndex::new(source.text.as_str())
        .offset(LinePosition::new(position.line, position.character), encoding)?;
    let target = analysis.definition_at(id, offset);
    let location = |span: Span| {
        let file = analysis.file(span.file)?;
        let index = LineIndex::new(file.text.as_str());
        let to_position = |byte| {
            let pos = index.position(byte, encoding);
            Position::new(pos.line, pos.character)
        };
        let uri = Url::from_file_path(root.join(file.path())).ok()?;
        Some(Location::new(
            uri,
            Range::new(to_position(span.range.start), to_position(span.range.end)),
        ))
    };
    let value = match operation {
        "definition" => serde_json::to_value(target.and_then(location)).ok()?,
        "references" => {
            let locations: Vec<_> = analysis
                .references(id, offset)
                .into_iter()
                .filter(|span| include_declaration || Some(*span) != target)
                .filter_map(location)
                .collect();
            serde_json::to_value(locations).ok()?
        }
        "hover" => analysis
            .hover_at(id, offset)
            .map(|hover| serde_json::json!({"contents":{"kind":"plaintext","value":hover.label}}))
            .unwrap_or_default(),
        _ => return None,
    };
    Some(Answer {
        value,
        resolved: target.is_some(),
        diagnostics: analysis.files().iter().map(|file| analysis.diagnostics(file.id).len()).sum(),
        files: analysis.files().len(),
    })
}
