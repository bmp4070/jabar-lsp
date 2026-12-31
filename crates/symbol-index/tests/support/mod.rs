//! Synthetic scip-java style shards for symbol-selection tests.
//!
//! The symbols follow scip-java's grammar, which is what selection classifies
//! on: a type ends in `#`, a constructor is `` `<init>`(...). `` under its
//! owner. The names are invented; nothing here comes from a real codebase.
#![allow(dead_code)]

use protobuf::Message as _;
use scip::types::{Document, Index, Occurrence, SymbolInformation, SymbolRole};
use std::path::{Path, PathBuf};
use symbol_index::disk::{DiskDefinitionIndex, Segments};
use symbol_index::{ShardMetadata, SymbolIndex};

pub const PAY: &str = "semanticdb maven . . com/acme/pay/";

pub fn ty(name: &str) -> String {
    format!("{PAY}{name}#")
}
pub fn ctor(owner: &str, overload: &str) -> String {
    format!("{PAY}{owner}#`<init>`({overload}).")
}
pub fn method(owner: &str, name: &str) -> String {
    format!("{PAY}{owner}#{name}().")
}
pub fn field(owner: &str, name: &str) -> String {
    format!("{PAY}{owner}#{name}.")
}

/// One occurrence: (line, start col, end col, symbol, is_definition, is_import).
#[derive(Clone)]
pub struct Occ {
    pub range: [i32; 3],
    pub symbol: String,
    pub definition: bool,
    pub import: bool,
}

pub fn def(line: i32, start: i32, end: i32, symbol: impl Into<String>) -> Occ {
    Occ { range: [line, start, end], symbol: symbol.into(), definition: true, import: false }
}
pub fn reference(line: i32, start: i32, end: i32, symbol: impl Into<String>) -> Occ {
    Occ { range: [line, start, end], symbol: symbol.into(), definition: false, import: false }
}
pub fn import(line: i32, start: i32, end: i32, symbol: impl Into<String>) -> Occ {
    Occ { range: [line, start, end], symbol: symbol.into(), definition: false, import: true }
}

pub fn document(path: &str, occurrences: &[Occ]) -> Document {
    let mut doc = Document::new();
    doc.relative_path = path.into();
    for occ in occurrences {
        let mut o = Occurrence::new();
        o.symbol = occ.symbol.clone();
        o.range = occ.range.to_vec();
        o.symbol_roles = (if occ.definition { SymbolRole::Definition as i32 } else { 0 })
            | (if occ.import { SymbolRole::Import as i32 } else { 0 });
        doc.occurrences.push(o);
        if occ.definition && !doc.symbols.iter().any(|s| s.symbol == occ.symbol) {
            let mut info = SymbolInformation::new();
            info.symbol = occ.symbol.clone();
            info.display_name = occ
                .symbol
                .rsplit(['#', '/', '.'])
                .find(|s| !s.is_empty())
                .unwrap_or("")
                .trim_matches('`')
                .into();
            doc.symbols.push(info);
        }
    }
    doc
}

pub fn shard(documents: Vec<Document>) -> Vec<u8> {
    let mut index = Index::new();
    index.documents = documents;
    index.write_to_bytes().unwrap()
}

/// The shard that declares `PaymentService`: the class name carries both the
/// class and its implicit default constructor, in either emission order.
pub fn payment_service_shard(constructor_first: bool) -> Vec<u8> {
    let class = def(3, 13, 27, ty("PaymentService"));
    let implicit = def(3, 13, 27, ctor("PaymentService", ""));
    let mut occs = if constructor_first { vec![implicit, class] } else { vec![class, implicit] };
    occs.push(def(5, 16, 23, method("PaymentService", "execute")));
    shard(vec![document("pay/PaymentService.java", &occs)])
}

/// Lines of `PaymentConsumer.java`:
/// 2 `import java.util.List;` (and our own type is in the same package)
/// 5 `new PaymentService()` on the field initialiser
/// 6 `List<PaymentService>`
/// 8 `instance.execute()`
/// 9 `PaymentService.class`
pub fn payment_consumer_shard() -> Vec<u8> {
    let service = ty("PaymentService");
    shard(vec![document(
        "pay/PaymentConsumer.java",
        &[
            import(2, 12, 16, "semanticdb maven jdk 11 java/util/List#"),
            def(4, 13, 28, ty("PaymentConsumer")),
            def(4, 13, 28, ctor("PaymentConsumer", "")),
            reference(5, 36, 50, ctor("PaymentService", "")),
            reference(6, 11, 25, service.clone()),
            reference(7, 22, 36, service.clone()),
            reference(8, 13, 20, method("PaymentService", "execute")),
            reference(9, 20, 34, service),
        ],
    )])
}

/// A class with two explicit constructors; its class name is a different range.
pub fn explicit_constructor_shard() -> Vec<u8> {
    shard(vec![document(
        "pay/ExplicitConstructor.java",
        &[
            def(2, 13, 32, ty("ExplicitConstructor")),
            def(4, 11, 30, ctor("ExplicitConstructor", "")),
            def(8, 11, 30, ctor("ExplicitConstructor", "+1")),
            // `this()` in the second constructor chains to the first.
            reference(9, 8, 12, ctor("ExplicitConstructor", "")),
        ],
    )])
}

pub struct Backends {
    pub memory: SymbolIndex,
    pub snapshot: SymbolIndex,
    pub disk: DiskDefinitionIndex,
    pub segments: DiskDefinitionIndex,
    _dirs: Vec<tempfile::TempDir>,
}

/// Builds every backend from the same shards, read in the given order. Shard
/// files are named so a directory scan visits them in that order too.
pub fn backends(shards: &[Vec<u8>]) -> Backends {
    let mut memory = SymbolIndex::default();
    for (i, bytes) in shards.iter().enumerate() {
        assert!(memory.add_shard(bytes, &format!("shard-{i}")));
    }

    let mut snapshot_bytes = Vec::new();
    memory.write_snapshot(&mut snapshot_bytes).unwrap();
    let snapshot = SymbolIndex::read_snapshot(snapshot_bytes.as_slice()).unwrap();

    let tmp = tempfile::tempdir().unwrap();
    let disk_path = tmp.path().join("single");
    DiskDefinitionIndex::create_new(&disk_path, &memory, || true).unwrap();
    let disk = DiskDefinitionIndex::open(&disk_path).unwrap();

    let shard_dir = tmp.path().join("shards");
    std::fs::create_dir(&shard_dir).unwrap();
    for (i, bytes) in shards.iter().enumerate() {
        std::fs::write(shard_dir.join(format!("{i:02}.scip")), bytes).unwrap();
    }
    let metadata: Vec<ShardMetadata> = SymbolIndex::scan_shards(&shard_dir).unwrap();
    let seg_path = tmp.path().join("segments");
    // A target of one shard per segment forces genuinely separate segments.
    let (layout, _pieces, _) =
        Segments::build_with_target(&seg_path, &shard_dir, &metadata, None, 1, || true).unwrap();
    let segments = layout.open(&seg_path).unwrap();
    Backends { memory, snapshot, disk, segments, _dirs: vec![tmp] }
}

pub fn temp_path(dir: &Path, name: &str) -> PathBuf {
    dir.join(name)
}
