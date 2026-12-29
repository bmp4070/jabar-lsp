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
        ] {
            if missing {
                self.warnings.push(message.into());
                self.status = QueryStatus::RequirementsUnsatisfied;
            }
        }
        if self.status == QueryStatus::RequirementsUnsatisfied {
            self.results.clear();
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
