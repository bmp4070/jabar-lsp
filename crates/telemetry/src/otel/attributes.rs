//! The complete set of values that may be exported.
//!
//! Every value here is a `&'static str` chosen by a `match` over an enum in
//! this crate, or a number. There is deliberately no function that takes a
//! `String`: a path, symbol or error message cannot reach an exporter without
//! changing this file.

use opentelemetry::{Key, KeyValue};

use crate::{EmptyReason, Failure, Op, Outcome, QueryRecord};

pub const OPERATION: Key = Key::from_static_str("jabar.operation");
pub const OUTCOME: Key = Key::from_static_str("jabar.outcome");
pub const OUTCOME_REASON: Key = Key::from_static_str("jabar.outcome.reason");
pub const FRESHNESS: Key = Key::from_static_str("jabar.freshness");
pub const RESULT_COUNT: Key = Key::from_static_str("jabar.result.count");
pub const TRUNCATED: Key = Key::from_static_str("jabar.result.truncated");

pub fn operation(op: Op) -> &'static str {
    match op {
        Op::WorkspaceSymbol => "workspace_symbol",
        Op::GoToDefinition => "definition",
        Op::FindReferences => "references",
        Op::Hover => "hover",
        Op::DocumentSymbol => "document_symbol",
        Op::GoToImplementation => "implementation",
        Op::PrepareCallHierarchy => "prepare_call_hierarchy",
        Op::IncomingCalls => "incoming_calls",
        Op::OutgoingCalls => "outgoing_calls",
        Op::BspInverseSources => "bsp_inverse_sources",
        Op::BspTargetQuery => "bsp_target_query",
        Op::IndexBuild => "index_build",
        Op::SliceLoad => "slice_load",
    }
}

fn outcome(outcome: &Outcome) -> (&'static str, Option<&'static str>) {
    match outcome {
        Outcome::Answered { .. } => ("answered", None),
        Outcome::Empty { reason } => ("empty", Some(empty_reason(*reason))),
        Outcome::Failed { failure: f } => ("failed", Some(failure(*f))),
        Outcome::Cancelled => ("cancelled", None),
    }
}

fn empty_reason(reason: EmptyReason) -> &'static str {
    match reason {
        EmptyReason::NoMatch => "no_match",
        EmptyReason::IndexNotReady => "index_not_ready",
        EmptyReason::IndexStale => "index_stale",
        EmptyReason::TargetNotLoaded => "target_not_loaded",
        EmptyReason::FileNotIndexed => "file_not_indexed",
        EmptyReason::UnsupportedPath => "unsupported_path",
    }
}

fn failure(failure: Failure) -> &'static str {
    match failure {
        Failure::BuildServer => "build_server",
        Failure::Io => "io",
        Failure::ArchiveDecode => "archive_decode",
        Failure::Panic => "panic",
        Failure::BadRequest => "bad_request",
        Failure::IndexUnavailable => "index_unavailable",
        Failure::Internal => "internal",
    }
}

fn freshness(stale: bool) -> &'static str {
    if stale { "stale" } else { "current" }
}

/// Low-cardinality attributes shared by the metric and the span.
pub fn common(record: &QueryRecord) -> Vec<KeyValue> {
    let (outcome, reason) = outcome(&record.outcome);
    let mut attrs = vec![
        KeyValue::new(OPERATION, operation(record.op)),
        KeyValue::new(OUTCOME, outcome),
        KeyValue::new(FRESHNESS, freshness(record.stale)),
    ];
    if let Some(reason) = reason {
        attrs.push(KeyValue::new(OUTCOME_REASON, reason));
    }
    attrs
}

/// Span-only attributes: per-request numbers that would explode metric
/// cardinality.
pub fn span(record: &QueryRecord) -> Vec<KeyValue> {
    let mut attrs = common(record);
    if let Outcome::Answered { returned, total } = record.outcome {
        attrs.push(KeyValue::new(RESULT_COUNT, returned.min(i64::MAX as usize) as i64));
        attrs.push(KeyValue::new(TRUNCATED, returned < total));
    }
    attrs
}
