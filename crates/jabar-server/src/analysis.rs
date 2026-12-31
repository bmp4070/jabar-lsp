//! Versioned agent responses. Coverage, resolution and freshness are independent.
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BackendKind {
    NativeSyntax,
    NativeSemantic,
    Scip,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ResolutionKind {
    CompilerIndexed,
    NativeResolved,
    SyntacticDeclaration,
    Unresolved,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Freshness {
    Current,
    Stale,
    Unknown,
    Checking,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CoverageState {
    Complete,
    Partial,
    Unknown,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum QueryStatus {
    Resolved,
    NoMatch,
    Unresolved,
    FileNotIndexed,
    IndexLoading,
    IndexUnavailable,
    Stale,
    Unsupported,
    RequirementsUnsatisfied,
    /// Several symbols occupy the requested source range and nothing in the
    /// index tells them apart. No symbol is selected; see `candidates`.
    Ambiguous,
}

/// One symbol that could be meant at an ambiguous position.
#[derive(Serialize)]
pub struct Candidate {
    pub kind: &'static str,
    pub name: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Coverage {
    pub state: CoverageState,
    pub scope: &'static str,
    pub indexed_targets: Option<usize>,
    pub expected_targets: Option<usize>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QueryResult {
    pub schema_version: u8,
    pub status: QueryStatus,
    pub symbol: Option<String>,
    pub backends: Vec<BackendKind>,
    pub resolution: ResolutionKind,
    pub freshness: Freshness,
    pub coverage: Coverage,
    pub generation: String,
    pub total: Option<usize>,
    pub returned: usize,
    pub truncated: bool,
    pub next_cursor: Option<String>,
    pub warnings: Vec<String>,
    pub stale_results_suppressed: usize,
    /// Present only for `status: "ambiguous"`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub candidates: Vec<Candidate>,
    /// What was established about the source files this answer consulted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provenance: Option<crate::freshness::ProvenanceReport>,
    pub results: Vec<Value>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Requirements {
    pub require_fresh: bool,
    pub require_complete: bool,
    pub require_semantic: bool,
    pub require_compiler: bool,
}

impl QueryResult {
    pub fn new(generation: String) -> Self {
        Self {
            schema_version: 1,
            status: QueryStatus::Unresolved,
            symbol: None,
            backends: vec![],
            resolution: ResolutionKind::Unresolved,
            freshness: Freshness::Unknown,
            coverage: Coverage {
                state: CoverageState::Unknown,
                scope: "workspace",
                indexed_targets: None,
                expected_targets: None,
            },
            generation,
            total: None,
            returned: 0,
            truncated: false,
            next_cursor: None,
            warnings: vec![],
            stale_results_suppressed: 0,
            candidates: vec![],
            provenance: None,
            results: vec![],
        }
    }

    pub fn enforce(&mut self, requirements: Requirements) {
        let semantic = matches!(
            self.resolution,
            ResolutionKind::CompilerIndexed | ResolutionKind::NativeResolved
        );
        for (missing, message) in [
            (
                requirements.require_fresh
                    && (self.freshness != Freshness::Current
                        || self.resolution == ResolutionKind::Unresolved),
                "source freshness is unverified",
            ),
            (
                requirements.require_complete
                    && (self.coverage.state != CoverageState::Complete
                        || self.truncated
                        || self.total.is_none()),
                "complete enumeration is unverified",
            ),
            (requirements.require_semantic && !semantic, "semantic resolution is unavailable"),
            (
                requirements.require_compiler && self.resolution != ResolutionKind::CompilerIndexed,
                "compiler evidence is unavailable",
            ),
            // A compiler-indexed answer is only compiler-grade if the index
            // was built from the bytes now on disk. An unverified or changed
            // source fails closed, whatever the shard says.
            (
                requirements.require_compiler
                    && self.resolution == ResolutionKind::CompilerIndexed
                    && !self.provenance.as_ref().is_some_and(|p| p.compiler_input_verified),
                "compiler input provenance is unverified",
            ),
        ] {
            if missing {
                self.warnings.push(message.into());
                self.status = QueryStatus::RequirementsUnsatisfied;
            }
        }
        if self.status == QueryStatus::RequirementsUnsatisfied {
            self.results.clear();
            self.candidates.clear();
            self.returned = 0;
            self.next_cursor = None;
            self.truncated = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unsatisfied_requirements_do_not_leak_ambiguous_candidates() {
        let mut result = QueryResult::new("1".into());
        result.status = QueryStatus::Ambiguous;
        result.candidates.push(Candidate { kind: "field", name: "x".into() });
        result.enforce(Requirements { require_fresh: true, ..Requirements::default() });
        assert_eq!(result.status, QueryStatus::RequirementsUnsatisfied);
        assert!(result.candidates.is_empty());
        assert!(serde_json::to_value(&result).unwrap().get("candidates").is_none());
    }

    #[test]
    fn ambiguity_serialises_candidates_and_no_symbol() {
        let mut result = QueryResult::new("1".into());
        result.status = QueryStatus::Ambiguous;
        result.candidates.push(Candidate { kind: "field", name: "x".into() });
        let json = serde_json::to_value(&result).unwrap();
        assert_eq!(json["status"], "ambiguous");
        assert!(json["symbol"].is_null());
        assert_eq!(json["candidates"][0]["name"], "x");
        // Other statuses do not grow the field.
        let plain = serde_json::to_value(QueryResult::new("1".into())).unwrap();
        assert!(plain.get("candidates").is_none());
    }

    #[test]
    fn unknown_evidence_cannot_satisfy_strict_queries() {
        let mut result = QueryResult::new("1".into());
        result.enforce(Requirements {
            require_complete: true,
            require_fresh: true,
            ..Default::default()
        });
        let json = serde_json::to_value(result).unwrap();
        assert_eq!(json["schemaVersion"], 1);
        assert_eq!(json["status"], "requirements_unsatisfied");
        assert_eq!(json["coverage"]["state"], "unknown");
        assert_eq!(json["freshness"], "unknown");
        assert!(json["total"].is_null());
    }
}
