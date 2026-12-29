//! The BEP supplies positive evidence about targets that emitted events.
//! A missing event is not proof that a target was skipped.
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    io::BufRead,
};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BuildCoverage {
    pub schema_version: u8,
    pub target_patterns: Vec<String>,
    pub exit_code: Option<i32>,
    pub state: String,
    pub failed: BTreeSet<String>,
    pub skipped: BTreeSet<String>,
    pub outputs: BTreeMap<String, Vec<String>>,
    pub expected_targets: Option<usize>,
}

impl BuildCoverage {
    pub(crate) fn read(input: impl BufRead, patterns: &[String], exit_code: Option<i32>) -> Self {
        let mut coverage = Self {
            schema_version: 1,
            target_patterns: patterns.to_vec(),
            exit_code,
            state: "unknown".into(),
            failed: BTreeSet::new(),
            skipped: BTreeSet::new(),
            outputs: BTreeMap::new(),
            expected_targets: None,
        };
        let mut groups = BTreeMap::new();
        let mut sets = BTreeMap::new();
        for line in input.lines().map_while(Result::ok) {
            let Ok(event) = serde_json::from_str::<Value>(&line) else { continue };
            if let Some(id) = event["id"]["namedSet"]["id"].as_str() {
                let set = &event["namedSetOfFiles"];
                let files = set["files"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|file| {
                        let name = file["name"].as_str()?;
                        if !name.ends_with(".scip") {
                            return None;
                        }
                        let mut path = file["pathPrefix"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(Value::as_str)
                            .collect::<Vec<_>>();
                        path.push(name);
                        Some(path.join("/"))
                    })
                    .collect::<Vec<_>>();
                sets.insert(id.to_owned(), (files, ids(&set["fileSets"])));
            }
            let target = &event["id"]["targetCompleted"];
            let Some(label) = target["label"].as_str() else { continue };
            if event["aborted"]["reason"] == "SKIPPED" {
                coverage.skipped.insert(label.to_owned());
                continue;
            }
            if event["completed"]["success"] == false || event["aborted"].is_object() {
                coverage.failed.insert(label.to_owned());
                continue;
            }
            if target["aspect"].as_str().is_some_and(|a| a.contains("scip_java"))
                && event["completed"]["success"] == true
            {
                let mut found = false;
                for group in event["completed"]["outputGroup"].as_array().into_iter().flatten() {
                    if group["name"] == "scip" {
                        groups
                            .entry(label.to_owned())
                            .or_insert_with(Vec::new)
                            .extend(ids(&group["fileSets"]));
                        found = true;
                    }
                }
                if !found {
                    coverage.skipped.insert(label.to_owned());
                }
            }
        }
        for (label, mut pending) in groups {
            let mut visited = BTreeSet::new();
            let mut files = BTreeSet::new();
            while let Some(id) = pending.pop() {
                if visited.insert(id.clone())
                    && let Some((paths, children)) = sets.get(&id)
                {
                    files.extend(paths.iter().cloned());
                    pending.extend(children.iter().cloned());
                }
            }
            if !files.is_empty() {
                coverage.outputs.insert(label, files.into_iter().collect());
            }
        }
        if exit_code != Some(0) || !coverage.failed.is_empty() || !coverage.skipped.is_empty() {
            coverage.state = "partial".into()
        }
        coverage
    }
}

fn ids(sets: &Value) -> Vec<String> {
    sets.as_array()
        .into_iter()
        .flatten()
        .filter_map(|entry| entry["id"].as_str().map(str::to_owned))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn partial_build_maps_nested_output_sets_and_failed_targets() {
        let input=br#"{"id":{"targetCompleted":{"label":"//a:lib","aspect":"scip_java"}},"completed":{"success":true,"outputGroup":[{"name":"scip","fileSets":[{"id":"1"}]}]}}
{"id":{"targetCompleted":{"label":"//b:lib"}},"completed":{"success":false}}
{"id":{"namedSet":{"id":"1"}},"namedSetOfFiles":{"fileSets":[{"id":"2"}]}}
{"id":{"namedSet":{"id":"2"}},"namedSetOfFiles":{"files":[{"name":"a/lib.scip"}]}}
"#;
        let report = BuildCoverage::read(&input[..], &["//...".into()], Some(3));
        assert_eq!(report.state, "partial");
        assert_eq!(report.outputs["//a:lib"], ["a/lib.scip"]);
        assert!(report.failed.contains("//b:lib"));
        assert_eq!(report.expected_targets, None);
    }
}
