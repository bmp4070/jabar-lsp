use ristretto_compiler::{Analysis, CompilerOptions, MemoryFileSystem, Workspace};
use std::{path::Path, sync::Arc, time::Instant};

fn load(ws: &mut Workspace, dir: &Path) {
    for entry in dir.read_dir().unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            load(ws, &path);
        } else if path.extension().is_some_and(|e| e == "java") {
            ws.set_file(&path, std::fs::read_to_string(&path).unwrap());
        }
    }
}

fn refs(a: &Analysis, path: &str, marker: &str) -> usize {
    let file = a.file_id(Path::new(path)).unwrap();
    let offset = a.file(file).unwrap().text.as_str().find(marker).unwrap() as u32;
    let target = a.definition_at(file, offset).unwrap();
    let refs = a.references(file, offset);
    let files = refs
        .iter()
        .filter(|s| **s != target)
        .map(|s| s.file)
        .collect::<std::collections::HashSet<_>>();
    let count = refs.iter().filter(|s| **s != target).count();
    println!("{path} {marker}: {count} references in {} files", files.len());
    count
}

fn main() {
    let mut args = std::env::args().skip(1);
    let size: usize = args.next().unwrap_or_default().parse().unwrap_or(0);
    let no_system = args.next().as_deref() != Some("system");
    let mut ws = Workspace::new(
        CompilerOptions { no_system, use_default_class_path: false, ..Default::default() },
        Arc::new(MemoryFileSystem::new()),
    )
    .unwrap();
    let root = "fixtures/megarepo/java";
    load(&mut ws, Path::new(root));
    for i in 0..size {
        ws.set_file(
            format!("C{i}.java"),
            format!("class C{i} {{ int value(int a) {{ return a + 1; }} }}"),
        );
    }
    let started = Instant::now();
    let a = ws.analysis();
    println!(
        "{} files, analysis {:?}, {} diagnostics, no_system={no_system}",
        a.files().len(),
        started.elapsed(),
        a.files().iter().map(|f| a.diagnostics(f.id).len()).sum::<usize>()
    );
    let clock = "fixtures/megarepo/java/com/acme/core/Clock.java";
    assert_eq!(refs(&a, clock, "nowMillis"), 2);
    assert_eq!(refs(&a, "fixtures/megarepo/java/com/acme/core/SystemClock.java", "nowMillis"), 0);
    assert_eq!(
        refs(&a, "fixtures/megarepo/java/com/acme/util/Preconditions.java", "checkNotNull(T"),
        30
    );
    let consumer = Path::new("fixtures/megarepo/java/com/acme/policy/CircuitBreakerPolicy.java");
    let text = std::fs::read_to_string(consumer).unwrap().replacen("clock.nowMillis()", "0L", 1);
    drop(a);
    let started = Instant::now();
    ws.set_file(consumer, text);
    let a = ws.analysis();
    println!("edit {:?}", started.elapsed());
    assert_eq!(refs(&a, clock, "nowMillis"), 1);
    let overload = "class O { void f(int x) {} void f(long x) {} void g() { f(1); f(1L); } }";
    ws.set_file("O.java", overload);
    let a = ws.analysis();
    let id = a.file_id(Path::new("O.java")).unwrap();
    for (call, decl) in [("f(1)", "f(int"), ("f(1L)", "f(long")] {
        let span = a.definition_at(id, overload.find(call).unwrap() as u32);
        println!(
            "{call} resolves to {decl}: {}",
            span.is_some_and(
                |s| s.file == id && s.range.start as usize == overload.find(decl).unwrap()
            )
        );
    }
    let mut parser = tree_sitter::Parser::new();
    parser.set_language(&tree_sitter_java::LANGUAGE.into()).unwrap();
    for (name, source) in [
        ("broken", "class Broken { void valid() {} void half("),
        ("module", "import module java.base; class M {}"),
        ("constructor", "class C extends B { C() { int n = 1; super(); } } class B {}"),
    ] {
        ws.set_file("Probe.java", source);
        let a = ws.analysis();
        let id = a.file_id(Path::new("Probe.java")).unwrap();
        println!(
            "{name}: tree-sitter error={}, Ristretto diagnostics={}, symbols={}",
            parser.parse(source, None).unwrap().root_node().has_error(),
            a.diagnostics(id).len(),
            a.document_symbols(id).len()
        );
    }
}
