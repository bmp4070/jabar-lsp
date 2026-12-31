//! Deterministic Java-aware symbol selection at a source position.
//!
//! Every case is resolved through every backend (in-memory, restored snapshot,
//! single SQLite generation, multi-segment SQLite) and every shard order, and
//! all of them must agree. Selection may not depend on interning order.

mod support;
use support::*;
use symbol_index::{ResolutionReason, SymbolIndex};

type Resolved = (Option<String>, Vec<String>, ResolutionReason);

fn memory(index: &SymbolIndex, path: &str, line: u32, col: u32) -> Resolved {
    let r = index.resolve_at(path, line, col);
    (r.selected.map(str::to_owned), r.candidates.into_iter().map(str::to_owned).collect(), r.reason)
}

/// Resolves `(path, line, col)` in every backend and asserts they agree.
fn resolve(b: &Backends, path: &str, line: u32, col: u32) -> Resolved {
    let expected = memory(&b.memory, path, line, col);
    assert_eq!(memory(&b.snapshot, path, line, col), expected, "restored snapshot");
    for (name, disk) in [("sqlite", &b.disk), ("segments", &b.segments)] {
        let r = disk.resolve_at(path, line, col).unwrap();
        assert_eq!((r.selected, r.candidates, r.reason), expected, "{name}");
    }
    expected
}

fn selected(b: &Backends, path: &str, line: u32, col: u32) -> Option<String> {
    resolve(b, path, line, col).0
}

/// Every order of the two declaring shards and the consumer, with both
/// emission orders inside the declaring document.
fn permutations() -> Vec<Vec<Vec<u8>>> {
    let mut all = Vec::new();
    for constructor_first in [false, true] {
        let service = payment_service_shard(constructor_first);
        let consumer = payment_consumer_shard();
        let explicit = explicit_constructor_shard();
        let parts = [service, consumer, explicit];
        for order in [[0, 1, 2], [0, 2, 1], [1, 0, 2], [1, 2, 0], [2, 0, 1], [2, 1, 0]] {
            all.push(order.iter().map(|&i| parts[i].clone()).collect());
        }
    }
    all
}

const SERVICE: &str = "pay/PaymentService.java";
const CONSUMER: &str = "pay/PaymentConsumer.java";
const EXPLICIT: &str = "pay/ExplicitConstructor.java";

#[test]
fn a_class_declaration_selects_the_type_not_its_implicit_constructor() {
    for shards in permutations() {
        let b = backends(&shards);
        let (symbol, candidates, reason) = resolve(&b, SERVICE, 3, 15);
        assert_eq!(symbol.as_deref(), Some(ty("PaymentService").as_str()));
        assert_eq!(reason, ResolutionReason::TypeDeclaration);
        // Both co-located symbols are reported, in symbol order, never by interning.
        assert_eq!(candidates, [ty("PaymentService"), ctor("PaymentService", "")]);
    }
}

#[test]
fn the_consumer_declaration_and_its_own_implicit_constructor_agree() {
    for shards in permutations() {
        let b = backends(&shards);
        assert_eq!(selected(&b, CONSUMER, 4, 15), Some(ty("PaymentConsumer")));
    }
}

#[test]
fn explicit_and_overloaded_constructors_keep_their_own_symbols() {
    for shards in permutations() {
        let b = backends(&shards);
        assert_eq!(selected(&b, EXPLICIT, 2, 15), Some(ty("ExplicitConstructor")));
        assert_eq!(selected(&b, EXPLICIT, 4, 12), Some(ctor("ExplicitConstructor", "")));
        assert_eq!(selected(&b, EXPLICIT, 8, 12), Some(ctor("ExplicitConstructor", "+1")));
        // `this()` chaining resolves to the constructor it calls.
        assert_eq!(selected(&b, EXPLICIT, 9, 9), Some(ctor("ExplicitConstructor", "")));
    }
}

#[test]
fn consumer_uses_resolve_to_what_they_name() {
    for shards in permutations() {
        let b = backends(&shards);
        // `new PaymentService()` is a constructor invocation.
        assert_eq!(selected(&b, CONSUMER, 5, 40), Some(ctor("PaymentService", "")));
        // A generic argument, a parameter type and a class literal are the type.
        assert_eq!(selected(&b, CONSUMER, 6, 12), Some(ty("PaymentService")));
        assert_eq!(selected(&b, CONSUMER, 7, 25), Some(ty("PaymentService")));
        assert_eq!(selected(&b, CONSUMER, 9, 22), Some(ty("PaymentService")));
        // A method invocation resolves the method.
        assert_eq!(selected(&b, CONSUMER, 8, 15), Some(method("PaymentService", "execute")));
        // An import resolves the imported symbol.
        assert_eq!(
            selected(&b, CONSUMER, 2, 13),
            Some("semanticdb maven jdk 11 java/util/List#".into())
        );
    }
}

#[test]
fn a_type_and_constructor_reference_at_one_range_selects_the_constructor() {
    // Some indexers attribute both to the type name of `new X()` or `X::new`.
    let shard = shard(vec![document(
        "pay/Wiring.java",
        &[
            reference(3, 10, 24, ty("PaymentService")),
            reference(3, 10, 24, ctor("PaymentService", "")),
            reference(4, 10, 24, ctor("PaymentService", "")),
            reference(4, 10, 24, ty("PaymentService")),
        ],
    )]);
    let b = backends(&[shard]);
    for line in [3, 4] {
        let (symbol, _, reason) = resolve(&b, "pay/Wiring.java", line, 12);
        assert_eq!(symbol, Some(ctor("PaymentService", "")));
        assert_eq!(reason, ResolutionReason::ConstructorInvocation);
    }
}

#[test]
fn a_constructor_method_reference_and_its_class_qualifier_are_distinct_ranges() {
    // `PaymentService::new`: the qualifier is the type, `new` is the constructor.
    let shard = shard(vec![document(
        "pay/Refs.java",
        &[
            reference(2, 10, 24, ty("PaymentService")),
            reference(2, 26, 29, ctor("PaymentService", "")),
        ],
    )]);
    let b = backends(&[shard]);
    assert_eq!(selected(&b, "pay/Refs.java", 2, 12), Some(ty("PaymentService")));
    assert_eq!(selected(&b, "pay/Refs.java", 2, 27), Some(ctor("PaymentService", "")));
}

#[test]
fn nested_classes_and_records_select_the_type_declaration() {
    let nested = format!("{PAY}Outer#Inner#");
    let nested_ctor = format!("{PAY}Outer#Inner#`<init>`().");
    let record = ty("Point");
    let canonical = ctor("Point", "+1");
    let compact = ctor("Point", "+2");
    let shard = shard(vec![document(
        "pay/Outer.java",
        &[
            def(1, 13, 18, ty("Outer")),
            def(1, 13, 18, ctor("Outer", "")),
            def(3, 17, 22, nested.clone()),
            def(3, 17, 22, nested_ctor),
            def(8, 14, 19, record.clone()),
            def(8, 14, 19, canonical),
            // A compact canonical constructor is written by the user, so it
            // keeps a range of its own.
            def(9, 8, 13, compact.clone()),
        ],
    )]);
    let b = backends(&[shard]);
    let p = "pay/Outer.java";
    assert_eq!(selected(&b, p, 1, 14), Some(ty("Outer")));
    assert_eq!(selected(&b, p, 3, 18), Some(nested));
    assert_eq!(selected(&b, p, 8, 15), Some(record));
    assert_eq!(selected(&b, p, 9, 9), Some(compact));
}

#[test]
fn a_narrower_nested_range_still_beats_a_wider_reference() {
    let shard = shard(vec![document(
        "pay/Generic.java",
        &[
            reference(2, 4, 30, "semanticdb maven jdk 11 java/util/Map#"),
            reference(2, 8, 22, ty("PaymentService")),
        ],
    )]);
    let b = backends(&[shard]);
    let (symbol, candidates, reason) = resolve(&b, "pay/Generic.java", 2, 10);
    assert_eq!(symbol, Some(ty("PaymentService")));
    assert!(candidates.is_empty(), "no equal-range symbols, so nothing to list");
    assert_eq!(reason, ResolutionReason::NarrowestRange);
    assert_eq!(
        selected(&b, "pay/Generic.java", 2, 5),
        Some("semanticdb maven jdk 11 java/util/Map#".into())
    );
}

#[test]
fn indistinguishable_symbols_are_ambiguous_and_never_picked_by_order() {
    // A record component declares a field and its accessor at one name.
    let x_field = field("Point", "x");
    let x_accessor = method("Point", "x");
    for swap in [false, true] {
        let mut occs = vec![def(8, 21, 22, x_field.clone()), def(8, 21, 22, x_accessor.clone())];
        if swap {
            occs.reverse();
        }
        let b = backends(&[shard(vec![document("pay/Point.java", &occs)])]);
        let (symbol, candidates, reason) = resolve(&b, "pay/Point.java", 8, 21);
        assert_eq!(symbol, None);
        assert_eq!(reason, ResolutionReason::Ambiguous);
        let mut expected = [x_field.clone(), x_accessor.clone()];
        expected.sort();
        assert_eq!(candidates, expected, "candidates are in symbol order");
        assert_eq!(b.memory.symbol_at("pay/Point.java", 8, 21), None);
    }
}

#[test]
fn one_declaration_among_references_is_selected_by_role() {
    let a = field("Point", "a");
    let b_ = field("Point", "b");
    let b = backends(&[shard(vec![document(
        "pay/Roles.java",
        &[def(1, 4, 9, a.clone()), reference(1, 4, 9, b_)],
    )])]);
    let (symbol, _, reason) = resolve(&b, "pay/Roles.java", 1, 5);
    assert_eq!(symbol, Some(a));
    assert_eq!(reason, ResolutionReason::SemanticRole);
}

#[test]
fn a_class_defined_in_two_shards_resolves_the_same_everywhere() {
    // The same declaration reached through two targets keeps one answer and
    // one site, whatever order the shards arrive in.
    let first = payment_service_shard(false);
    let second = payment_service_shard(true);
    for shards in [vec![first.clone(), second.clone()], vec![second, first]] {
        let b = backends(&shards);
        assert_eq!(selected(&b, SERVICE, 3, 20), Some(ty("PaymentService")));
        assert_eq!(b.memory.definition_sites(&ty("PaymentService")).len(), 1);
        assert_eq!(b.disk.definition_sites(&ty("PaymentService")).unwrap().len(), 1);
    }
}

#[test]
fn a_position_outside_every_occurrence_is_unresolved() {
    let b = backends(&permutations().remove(0));
    let (symbol, candidates, reason) = resolve(&b, SERVICE, 3, 40);
    assert_eq!((symbol, candidates.len(), reason), (None, 0, ResolutionReason::Unresolved));
    assert_eq!(resolve(&b, "pay/Missing.java", 0, 0).2, ResolutionReason::Unresolved);
}

#[test]
fn the_reference_population_is_identical_in_every_order_and_backend() {
    use symbol_index::disk::Query;
    let mut baseline: Option<Vec<(String, (u32, u32))>> = None;
    for shards in permutations() {
        let b = backends(&shards);
        for symbol in [ty("PaymentService"), ctor("PaymentService", "")] {
            let mut view = SymbolIndex::default();
            b.segments.load_symbol(&mut view, &symbol, Query::References).unwrap();
            let mut disk: Vec<_> = view
                .references(&symbol)
                .map(|r| (r.path.to_owned(), (r.range.start_line, r.range.start_col)))
                .collect();
            let mut memory: Vec<_> = b
                .memory
                .references(&symbol)
                .map(|r| (r.path.to_owned(), (r.range.start_line, r.range.start_col)))
                .collect();
            disk.sort();
            memory.sort();
            assert_eq!(disk, memory, "{symbol}");
            if symbol == ty("PaymentService") {
                match &baseline {
                    None => baseline = Some(memory),
                    Some(expected) => assert_eq!(&memory, expected, "shard order changed the refs"),
                }
            }
        }
    }
    // The class references are the three type usages, not the constructor call.
    assert_eq!(baseline.unwrap().len(), 3);
}
