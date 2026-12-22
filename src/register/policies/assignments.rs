//! Merge the assignment files of a policy into its document.
use super::{
    Assignment, Body, MAX_BATCH_BYTES, RuleSet, SCHEMA_TEXT, Waiver, canonicalize_entries,
    committed_text, is_policy, parse, validated,
};
use anyhow::{Context, Result, anyhow, bail};
use jsonschema::{Registry, Validator};
use serde::Deserialize;
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::LazyLock,
};

static SCHEMA: LazyLock<Result<Validator>> = LazyLock::new(|| {
    let policy: Value = serde_json::from_str(SCHEMA_TEXT)?;
    let schema = serde_json::from_str(include_str!(
        "../../../why/contracts/configuration/policy-assignment.schema.json"
    ))?;
    let id = policy["$id"]
        .as_str()
        .context("policy schema has no $id")?
        .to_owned();
    let registry = Registry::new().add(id, policy)?.prepare()?;
    jsonschema::options()
        .should_validate_formats(true)
        .with_registry(&registry)
        .build(&schema)
        .map_err(|error| {
            anyhow!(
                "cannot compile embedded policy assignment schema: {}",
                error.masked()
            )
        })
});

#[derive(Deserialize)]
struct AssignmentFile {
    rule_set: Value,
    assignments: Vec<Value>,
    #[serde(default)]
    waivers: Vec<Value>,
}

pub(super) fn policy_of(path: &Path) -> Option<PathBuf> {
    let collection = path.parent()?.parent()?;
    (path.file_name()? == "assignment.toml" && collection.file_name()? == "assignments")
        .then(|| collection.with_file_name("policy.toml"))
}

pub(super) fn by_policy(paths: &BTreeSet<PathBuf>) -> Result<BTreeMap<&Path, Vec<&Path>>> {
    let mut policies: BTreeMap<&Path, Vec<&Path>> = paths
        .iter()
        .filter(|path| is_policy(path))
        .map(|path| (path.as_path(), Vec::new()))
        .collect();
    for path in paths {
        if let Some(policy) = policy_of(path) {
            policies
                .get_mut(policy.as_path())
                .with_context(|| {
                    format!(
                        "{} belongs to {}, which is not in the current commit",
                        path.display(),
                        policy.display()
                    )
                })?
                .push(path);
        }
    }
    Ok(policies)
}

pub(super) fn merge(
    root: &Path,
    tree: &BTreeMap<&str, (&str, &str)>,
    policy: &Path,
    files: &[&Path],
    document: &mut Value,
    body: &mut Body,
) -> Result<()> {
    let mut declared: BTreeMap<RuleSet, &Path> = body
        .assignments
        .iter()
        .map(|entry| &entry.rule_set)
        .chain(body.waivers.iter().map(|entry| &entry.rule_set))
        .map(|rule_set| (rule_set.clone(), policy))
        .collect();
    for &file in files {
        let text = committed_text(root, file, MAX_BATCH_BYTES as u64, tree)?;
        merge_one(&text, file, &mut declared, document, body)
            .with_context(|| file.display().to_string())?;
    }
    Ok(())
}

fn merge_one<'a>(
    text: &str,
    file: &'a Path,
    declared: &mut BTreeMap<RuleSet, &'a Path>,
    document: &mut Value,
    body: &mut Body,
) -> Result<()> {
    let AssignmentFile {
        rule_set,
        mut assignments,
        mut waivers,
    } = validated(&SCHEMA, &parse(text)?)?;
    for entry in assignments.iter_mut().chain(&mut waivers) {
        entry["rule_set"] = rule_set.clone();
    }
    let mut parsed_assignments = parse_entries::<Assignment>(&assignments)?;
    let mut parsed_waivers = parse_entries::<Waiver>(&waivers)?;
    canonicalize_entries(&mut parsed_assignments, &mut parsed_waivers, &body.classes)?;
    let rule_set = parsed_assignments
        .first()
        .context("missing assignments")?
        .rule_set
        .clone();
    if let Some(other) = declared.insert(rule_set, file) {
        bail!("its Rule Set is also declared in {}", other.display());
    }
    append(document, "assignments", assignments)?;
    append(document, "waivers", waivers)?;
    body.assignments.append(&mut parsed_assignments);
    body.waivers.append(&mut parsed_waivers);
    Ok(())
}

fn parse_entries<T: serde::de::DeserializeOwned>(entries: &[Value]) -> Result<Vec<T>> {
    Ok(entries
        .iter()
        .map(T::deserialize)
        .collect::<Result<_, _>>()?)
}

fn append(document: &mut Value, list: &str, mut entries: Vec<Value>) -> Result<()> {
    if entries.is_empty() {
        return Ok(());
    }
    document
        .as_object_mut()
        .context("policy document is not a table")?
        .entry(list)
        .or_insert_with(|| Value::Array(Vec::new()))
        .as_array_mut()
        .context("policy entries are not a list")?
        .append(&mut entries);
    Ok(())
}
