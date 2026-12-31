//! Symbol selection at a source position, characterised on the PR #16 baseline.
//!
//! scip-java emits an implicit default constructor as a *definition* at exactly
//! the range of the class name. These tests pin what the baseline does with that
//! tie so the next commit's change is visible as a diff, not a claim.

mod support;
use support::*;

const CLASS_NAME: (&str, u32, u32, u32) = ("pay/PaymentService.java", 3, 13, 27);

fn at(index: &symbol_index::SymbolIndex) -> Option<String> {
    let (path, line, start, _) = CLASS_NAME;
    index.symbol_at(path, line, start + 2).map(str::to_owned)
}

/// BASELINE DEFECT (DEFECT-010): the winner of an equal-range tie is whichever
/// symbol was interned first, so the class name resolves to the class or to its
/// implicit constructor depending only on emission order.
#[test]
fn baseline_class_name_resolves_by_interning_order() {
    let class_first = backends(&[payment_service_shard(false)]).memory;
    let constructor_first = backends(&[payment_service_shard(true)]).memory;
    assert_eq!(at(&class_first).as_deref(), Some(ty("PaymentService").as_str()));
    assert_eq!(
        at(&constructor_first).as_deref(),
        Some(ctor("PaymentService", "").as_str()),
        "the implicit constructor is selected at the class name"
    );
}

/// BASELINE DEFECT: shard order alone flips the answer for the same sources,
/// because a consumer shard read first interns the constructor first.
#[test]
fn baseline_shard_order_changes_the_selection() {
    let service = payment_service_shard(false);
    let consumer = payment_consumer_shard();
    let a = backends(&[service.clone(), consumer.clone()]).memory;
    let b = backends(&[consumer, service]).memory;
    assert_eq!(at(&a).as_deref(), Some(ty("PaymentService").as_str()));
    assert_eq!(
        at(&b).as_deref(),
        Some(ctor("PaymentService", "").as_str()),
        "same shards, other order, other symbol"
    );
}

/// Unaffected today and must stay so: an explicit constructor has its own range.
#[test]
fn explicit_constructors_resolve_to_themselves() {
    let index = backends(&[explicit_constructor_shard()]).memory;
    let p = "pay/ExplicitConstructor.java";
    assert_eq!(index.symbol_at(p, 2, 15), Some(ty("ExplicitConstructor").as_str()));
    assert_eq!(index.symbol_at(p, 4, 12), Some(ctor("ExplicitConstructor", "").as_str()));
    assert_eq!(index.symbol_at(p, 8, 12), Some(ctor("ExplicitConstructor", "+1").as_str()));
    assert_eq!(index.symbol_at(p, 9, 9), Some(ctor("ExplicitConstructor", "").as_str()));
}
