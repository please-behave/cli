use crate::rule_digest::knowledge;
use anyhow::{Context, Result, anyhow};
use jsonschema::{Validator, error::ValidationErrorKind};
use serde_json::Value;
use std::{fmt, path::Path, sync::LazyLock};

pub(super) static RULE: LazyLock<Result<Validator>> = LazyLock::new(|| {
    compile(include_str!(
        "../../why/contracts/rule-knowledge/rule.schema.json"
    ))
});

pub(super) static RULE_SET: LazyLock<Result<Validator>> = LazyLock::new(|| {
    compile(include_str!(
        "../../why/contracts/rule-knowledge/ruleset.schema.json"
    ))
});

fn compile(schema: &str) -> Result<Validator> {
    let schema = serde_json::from_str(schema).context("cannot read embedded knowledge schema")?;
    jsonschema::validator_for(&schema).map_err(|error| {
        anyhow!(
            "cannot compile embedded knowledge schema: {}",
            error.masked()
        )
    })
}

#[derive(Debug)]
pub struct InvalidKnowledge(String);

impl fmt::Display for InvalidKnowledge {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for InvalidKnowledge {}

pub(super) fn validate(
    text: &str,
    path: &Path,
    id: &str,
    validator: &Result<Validator>,
) -> Result<Value> {
    let invalid = |field: &str, reason: &dyn fmt::Display| {
        let field = if field.is_empty() { "<root>" } else { field };
        InvalidKnowledge(format!(
            "{} ({id}), field {field}: {reason}",
            path.display()
        ))
    };
    let value = Value::Object(
        knowledge::parse(text).map_err(|error| invalid("", &format_args!("{error:#}")))?,
    );
    let validator = validator.as_ref().map_err(|error| anyhow!("{error:#}"))?;
    if let Err(error) = validator.validate(&value) {
        let mut field = error.instance_path().to_string();
        let property = match error.kind() {
            ValidationErrorKind::Required { property } => property.as_str(),
            ValidationErrorKind::AdditionalProperties { unexpected } => {
                unexpected.first().map(String::as_str)
            }
            _ => None,
        };
        if let Some(property) = property {
            field.push('/');
            field.push_str(&property.replace('~', "~0").replace('/', "~1"));
        }
        return Err(invalid(&field, &error.masked()).into());
    }
    Ok(value)
}
