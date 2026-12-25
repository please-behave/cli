#![cfg(unix)]
mod support;
use please::{
    VerificationMode,
    adapter::Configured,
    config, planner,
    report::{self, Status},
};
use std::{fs, os::unix::fs::PermissionsExt, path::Path};
use support::write;

fn fixture() -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    assert!(
        support::command("git")
            .args(["init", "--quiet"])
            .current_dir(root.path())
            .status()
            .unwrap()
            .success()
    );
    support::init_fixture(root.path());
    fs::remove_dir_all(root.path().join(".please/rules/checks")).unwrap();
    fs::remove_dir_all(root.path().join(".please/rules/reviews")).unwrap();
    support::commit_all(root.path());
    write(root.path(), "evidence", "Evidence\n");
    root
}
fn review(root: &Path, id: &str, adapter: &str, point: &str) {
    write(
        root,
        &format!(".please/rules/reviews/{id}/rule.toml"),
        &format!(
            "id = {id:?}\ndescription = 'Inspect evidence'\nrun_at = [{point:?}]\n[review]\nadapter = {adapter:?}\nprompt = 'prompt.md'\n"
        ),
    );
    write(
        root,
        &format!(".please/rules/reviews/{id}/prompt.md"),
        "Unique review instructions\n",
    );
}
fn adapter(root: &Path, id: &str, mode: &str, requirements: &str) {
    write(
        root,
        &format!(".please/adapters/{id}/adapter.toml"),
        &format!(
            "command = './tool'\nargs = [{mode:?}, '$HOME', '$(false)', '|', '']\ntimeout_seconds = 1\n[parameters]\nlabel = {id:?}\n{requirements}"
        ),
    );
}
fn tool(root: &Path) {
    write(
        root,
        "tool",
        r#"#!/usr/bin/env python3
import json, os, sys, time
mode = sys.argv[1]
assert sys.argv[2:] == ['$HOME', '$(false)', '|', '']
assert os.path.samefile(os.getcwd(), os.path.dirname(os.path.abspath(__file__)))
assert not [name for name in os.environ if name.startswith('PLEASE_')]
if mode == 'unread':
    time.sleep(30)
request = json.load(sys.stdin)
assert request['protocol_version'] == 1
assert request['execution_point'] == 'check' and os.path.isfile(request['context_file'])
assert os.path.isabs(request['context_file'])
prompt = request['prompt']
assert 'Unique review instructions' in prompt
assert request['response_schema']['required'] == ['reason', 'findings']
assert 'positive line number' in prompt
assert 'Changed files in scope' in prompt
reviews = request['reviews']
assert all(r['parameters']['label'] in ['first', 'second'] for r in reviews)
if mode == 'malformed':
    print('{"original-adapter-output": true}')
    sys.exit(0)
if mode == 'nonzero':
    print('original-adapter-error', file=sys.stderr)
    sys.exit(7)
if mode == 'signal':
    os.kill(os.getpid(), 9)
if mode == 'error':
    print('original-adapter-error', file=sys.stderr)
    sys.exit(2)
if mode == 'timeout':
    time.sleep(30)
if mode == 'oversized':
    print('x' * 70000)
    sys.exit(0)
findings = [{'message':'Evidence inspected','path':'evidence','line':1}]
print(json.dumps({'protocol_version':request['protocol_version'],'reason':'Evidence inspected','findings':findings}))
sys.exit(1 if mode == 'fail' else 3 if mode == 'structured-error' else 0)
"#,
    );
    fs::set_permissions(root.join("tool"), fs::Permissions::from_mode(0o755)).unwrap();
}
fn execute(root: &Path) -> report::Report {
    please::verify_project_at(
        config::load(root).unwrap(),
        &Configured,
        VerificationMode::AllRules,
        Some("check"),
        &mut |_| {},
    )
    .unwrap()
}
#[test]
// @verifies REQ-0223: requests contain review instructions and the exact response generation schema.
// @verifies REQ-0242: requests name an existing absolute run context file.
fn why_schemas_match_adapter_transport_and_generation_constraints() {
    // @verifies REQ-0222, REQ-0331, REQ-0332: actual messages carry the declared version and no other label is accepted.
    let root = fixture();
    tool(root.path());
    adapter(root.path(), "first", "ok", "");
    review(root.path(), "a", "first", "check");
    let path = root.path().join("tool");
    fs::write(
        &path,
        fs::read_to_string(&path).unwrap().replace(
            "print(json.dumps({'protocol_version':request['protocol_version'],'reason':'Evidence inspected','findings':findings}))",
            r"response = {'protocol_version':request['protocol_version'],'reason':'Evidence inspected','findings':findings}
with open('.please/reports/adapter-request.json', 'w') as f: json.dump(request, f)
with open('.please/reports/adapter-response.json', 'w') as f: json.dump(response, f)
print(json.dumps(response))",
        ),
    )
    .unwrap();
    let result = execute(root.path());
    assert_eq!(result.overall, Status::Pass, "{:?}", result.results);
    let load = |path: &str| -> serde_json::Value {
        serde_json::from_str(&fs::read_to_string(root.path().join(path)).unwrap()).unwrap()
    };
    let request = load(".please/reports/adapter-request.json");
    let response = load(".please/reports/adapter-response.json");
    let request_schema: serde_json::Value =
        serde_json::from_str(include_str!("../why/contracts/adapter/request.schema.json")).unwrap();
    let response_schema: serde_json::Value = serde_json::from_str(include_str!(
        "../why/contracts/adapter/response.schema.json"
    ))
    .unwrap();
    let requests = jsonschema::validator_for(&request_schema).unwrap();
    let responses = jsonschema::validator_for(&response_schema).unwrap();
    requests.validate(&request).unwrap();
    responses.validate(&response).unwrap();
    assert_eq!(request["protocol_version"], 1);
    assert_eq!(response["protocol_version"], 1);
    // @verifies REQ-0331: unsupported versions and invalid version types are rejected, not coerced.
    for version in unsupported_versions() {
        let mut invalid = request.clone();
        invalid["protocol_version"] = version.clone();
        assert!(!requests.is_valid(&invalid), "request {version}");
        let mut invalid = response.clone();
        invalid["protocol_version"] = version.clone();
        assert!(!responses.is_valid(&invalid), "response {version}");
    }
    let mut extension = request.clone();
    extension["future_field"] = true.into();
    assert!(requests.is_valid(&extension));
    let mut invalid = request.clone();
    invalid["reviews"]
        .as_array_mut()
        .unwrap()
        .push(request["reviews"][0].clone());
    assert!(!requests.is_valid(&invalid));
    for field in [
        "protocol_version",
        "context_file",
        "reviews",
        "response_schema",
    ] {
        let mut invalid = request.clone();
        invalid.as_object_mut().unwrap().remove(field);
        assert!(!requests.is_valid(&invalid), "missing {field}");
    }
    for (field, value) in [
        ("protocol_version", serde_json::json!(2)),
        ("status", serde_json::json!("PASS")),
        ("reason", serde_json::json!("two\nlines")),
        (
            "findings",
            serde_json::json!([{"message":"missing location keys"}]),
        ),
    ] {
        let mut invalid = response.clone();
        invalid[field] = value;
        assert!(!responses.is_valid(&invalid), "invalid {field}");
    }
    let mut telemetry = response.clone();
    telemetry["usage"] = serde_json::json!({"input_tokens": "unavailable"});
    assert!(responses.is_valid(&telemetry));

    let mut generation = response_schema;
    generation.as_object_mut().unwrap().remove("$schema");
    generation.as_object_mut().unwrap().remove("title");
    let properties = generation["properties"].as_object_mut().unwrap();
    properties.remove("protocol_version");
    properties.remove("usage");
    generation["required"] = serde_json::json!(["reason", "findings"]);
    assert_eq!(request["response_schema"], generation);
    let properties = &generation["properties"];
    assert_eq!(
        properties["reason"]["maxLength"],
        please::limits::MAX_SUMMARY_CHARS
    );
    assert_eq!(
        properties["explanation"]["maxLength"],
        please::limits::MAX_EXPLANATION_BYTES
    );
    assert_eq!(
        properties["findings"]["maxItems"],
        please::limits::MAX_FINDINGS
    );
    assert_eq!(
        properties["findings"]["items"]["properties"]["message"]["maxLength"],
        please::limits::MAX_FINDING_MESSAGE_BYTES
    );
}

#[test]
// @verifies REQ-0219: adapter arguments remain literal while review input arrives over stdin.
// @verifies REQ-0220: a repository-relative adapter runs successfully from the project root.
fn stdin_results_and_adapter_isolation() {
    // @verifies REQ-0092: selected reviews execute configured executable adapters and preserve isolated results.
    // @verifies REQ-0125: each review has its own planned call and result, including shared adapters.
    let root = fixture();
    tool(root.path());
    adapter(
        root.path(),
        "first",
        "ok",
        "[requirements]\nenv = ['PATH']\nexecutables = ['./tool', 'python3']\n",
    );
    adapter(root.path(), "second", "ok", "");
    for (id, reference) in [("a", "first"), ("b", "first"), ("c", "second")] {
        review(root.path(), id, reference, "check");
    }
    let project = config::load(root.path()).unwrap();
    assert_eq!(
        planner::build(&project, Some("check"), false)
            .unwrap()
            .plan
            .planned_model_calls,
        3
    );
    let result = execute(root.path());
    assert_eq!(result.overall, Status::Pass, "{:?}", result.results);
    assert_eq!(result.results.len(), 3);
    assert!(result.adapter_usage.is_none());
    assert_eq!(report::read(root.path()).unwrap().overall, Status::Pass);
}
#[test]
// @verifies REQ-0227: the adapter deadline also bounds delivery to a process that never reads stdin.
fn process_and_response_errors_never_pass_and_keep_original_output() {
    for mode in [
        "malformed",
        "nonzero",
        "signal",
        "error",
        "structured-error",
        "timeout",
        "unread",
        "oversized",
    ] {
        let root = fixture();
        tool(root.path());
        adapter(root.path(), "first", mode, "");
        review(root.path(), "a", "first", "check");
        if mode == "unread" {
            // Larger than the pipe capacity: stdin must remain inside the deadline.
            write(
                root.path(),
                ".please/rules/reviews/a/prompt.md",
                &format!("Unique review instructions\n{}", "\\\n".repeat(14000)),
            );
        }
        let start = std::time::Instant::now();
        let result = execute(root.path());
        assert_eq!(
            result.overall,
            Status::Error,
            "{mode}: {:?}",
            result.results
        );
        assert!(start.elapsed().as_secs() < 10, "{mode}");
        // @verifies REQ-0131: the original output of an ERROR is retained unmasked in the report.
        let item = result.results.iter().find(|r| r.kind == "review").unwrap();
        let output = |capture: &Option<please::process::Capture>| {
            capture.as_ref().map(|c| c.text.clone()).unwrap_or_default()
        };
        match mode {
            "nonzero" => {
                assert_eq!(item.exit_code, Some(7));
                assert!(output(&item.stderr).contains("original-adapter-error"));
                assert_eq!(
                    item.reason,
                    "Adapter exited with status 7, not 0 or 1; inspect captured output with please status --details"
                );
            }
            "signal" => assert!(item.reason.contains("Adapter terminated by signal;")),
            "error" => assert!(output(&item.stderr).contains("original-adapter-error")),
            "malformed" => assert!(output(&item.stdout).contains("original-adapter-output")),
            "structured-error" => {
                assert_eq!(item.exit_code, Some(3));
                assert!(output(&item.stdout).contains("Evidence inspected"));
            }
            "timeout" => {
                // The killed process leaves no exit status, but its captures are kept.
                assert_eq!(item.exit_code, None);
                assert!(item.stdout.is_some() && item.stderr.is_some());
            }
            "oversized" => {
                let stdout = item.stdout.as_ref().unwrap();
                assert!(stdout.truncated && stdout.total_bytes > 64 * 1024);
                assert_eq!(stdout.text.len(), 64 * 1024);
            }
            _ => {}
        }
        let saved = report::read(root.path()).unwrap();
        let saved = saved.results.iter().find(|r| r.kind == "review").unwrap();
        assert_eq!(saved.stderr.is_some(), item.stderr.is_some(), "{mode}");
        assert_eq!(saved.stdout.is_some(), item.stdout.is_some(), "{mode}");
    }
}
#[test]
// @verifies REQ-0221: credentials and executables are required only after checks permit a selected review.
fn runtime_requirements_are_deferred_until_selected_after_checks() {
    let root = fixture();
    tool(root.path());
    adapter(
        root.path(),
        "first",
        "ok",
        "[requirements]\nenv = ['TEST_MISSING_CREDENTIAL_71F52']\n",
    );
    review(root.path(), "a", "first", "pre-push");
    // Unused and inapplicable adapters do not require credentials, including plans.
    let project = config::load(root.path()).unwrap();
    assert!(
        planner::build(&project, Some("pre-push"), false)
            .unwrap()
            .plan
            .executable()
    );
    assert_eq!(execute(root.path()).overall, Status::Pass);
    review(root.path(), "a", "first", "check");
    support::check(root.path(), "gate", &["check"], "exit 1\n");
    let gated = execute(root.path());
    assert_eq!(gated.overall, Status::Fail);
    assert!(!format!("{:?}", gated.results).contains("required environment variable"));
    fs::remove_dir_all(root.path().join(".please/rules/checks")).unwrap();
    let result = execute(root.path());
    assert_eq!(result.overall, Status::Error);
    assert!(format!("{:?}", result.results).contains("required environment variable"));
    adapter(
        root.path(),
        "first",
        "ok",
        "[requirements]\nexecutables = ['please-missing-test-tool-71f52']\n",
    );
    assert!(format!("{:?}", execute(root.path()).results).contains("required executable"));
    adapter(root.path(), "first", "ok", "");
    fs::remove_file(root.path().join("tool")).unwrap();
    assert_eq!(execute(root.path()).overall, Status::Error);
}
#[test]
// @verifies REQ-0218: unknown adapter profile fields are rejected.
fn adapter_profileuration_is_strict_and_defaults_are_explicit() {
    let root = fixture();
    adapter(root.path(), "first", "ok", "");
    review(root.path(), "a", "first", "check");
    let path = root.path().join(".please/adapters/first/adapter.toml");
    let valid = fs::read_to_string(&path).unwrap();
    for invalid in [
        valid.replace("command = './tool'", "command = ''"),
        format!("adapter = 'unsupported'\n{valid}"),
        format!("{valid}\n[requirements]\nenv = ['BAD=NAME']\n"),
        format!("unknown = true\n{valid}"),
        format!("api_key = 'forbidden'\n{valid}"),
    ] {
        fs::write(&path, invalid).unwrap();
        assert!(config::load(root.path()).is_err());
    }
    fs::write(
        &path,
        valid.replace("timeout_seconds = 1", "timeout_seconds = 0"),
    )
    .unwrap();
    assert_eq!(
        config::load(root.path())
            .unwrap()
            .review_adapter(&config::load(root.path()).unwrap().reviews[0])
            .unwrap()
            .timeout_seconds,
        0
    );
    fs::write(path, valid).unwrap();
    let project = config::load(root.path()).unwrap();
    assert!(project.config.default_adapter.is_none());
    assert_eq!(
        project.review_adapter(&project.reviews[0]).unwrap().command,
        "./tool"
    );
    support::write_default_adapter(
        root.path(),
        "command = 'missing-but-valid'\ntimeout_seconds = 5\n",
    );
    assert_eq!(
        config::load(root.path()).unwrap().adapters["default"].command,
        "missing-but-valid"
    );
}
#[test]
// @verifies REQ-0224: adapter and review definitions have no authentication, model or tool settings outside the opaque parameters.
fn authentication_model_and_tool_settings_exist_only_as_opaque_parameters() {
    let root = fixture();
    adapter(root.path(), "first", "ok", "");
    review(root.path(), "a", "first", "check");
    let adapter_path = root.path().join(".please/adapters/first/adapter.toml");
    let review_path = root.path().join(".please/rules/reviews/a/rule.toml");
    let adapter_valid = fs::read_to_string(&adapter_path).unwrap();
    let review_valid = fs::read_to_string(&review_path).unwrap();
    let settings = [
        "api_key = 'x'",
        "token = 'x'",
        "auth = 'x'",
        "credentials = 'x'",
        "model = 'x'",
        "tools = ['x']",
        "allowed_tools = ['x']",
    ];
    for setting in settings {
        for (path, rejected) in [
            (&adapter_path, format!("{setting}\n{adapter_valid}")),
            (&review_path, format!("{setting}\n{review_valid}")),
            (&review_path, format!("{review_valid}{setting}\n")),
        ] {
            fs::write(path, rejected).unwrap();
            assert!(config::load(root.path()).is_err(), "{setting}");
            fs::write(&adapter_path, &adapter_valid).unwrap();
            fs::write(&review_path, &review_valid).unwrap();
        }
    }
    fs::write(
        &adapter_path,
        format!("{adapter_valid}{}\n", settings.join("\n")),
    )
    .unwrap();
    fs::write(
        &review_path,
        format!(
            "{review_valid}[review.parameters]\n{}\n",
            settings.join("\n")
        ),
    )
    .unwrap();
    assert!(config::load(root.path()).is_ok());
}
#[test]
// @verifies REQ-0123: no cost or total token budget setting exists and the report states neither.
fn reviews_have_no_cost_estimate_or_token_budget() {
    fn keys(value: &serde_json::Value, found: &mut Vec<String>) {
        match value {
            serde_json::Value::Object(map) => {
                for (key, value) in map {
                    found.push(key.to_lowercase());
                    keys(value, found);
                }
            }
            serde_json::Value::Array(items) => items.iter().for_each(|item| keys(item, found)),
            _ => {}
        }
    }
    let root = fixture();
    adapter(root.path(), "first", "ok", "");
    review(root.path(), "a", "first", "check");
    let adapter_path = root.path().join(".please/adapters/first/adapter.toml");
    let review_path = root.path().join(".please/rules/reviews/a/rule.toml");
    let adapter_valid = fs::read_to_string(&adapter_path).unwrap();
    let review_valid = fs::read_to_string(&review_path).unwrap();
    for setting in [
        "token_budget = 1",
        "max_total_tokens = 1",
        "max_cost = 1",
        "price_per_token = 1",
    ] {
        for (path, rejected) in [
            (&adapter_path, format!("{setting}\n{adapter_valid}")),
            (&review_path, format!("{review_valid}{setting}\n")),
        ] {
            fs::write(path, rejected).unwrap();
            assert!(config::load(root.path()).is_err(), "{setting}");
            fs::write(&adapter_path, &adapter_valid).unwrap();
            fs::write(&review_path, &review_valid).unwrap();
        }
    }
    write(
        root.path(),
        "tool",
        r"#!/usr/bin/env python3
import json, sys
request = json.load(sys.stdin)
usage = {'input_tokens':10,'cached_input_tokens':3,'output_tokens':4}
finding = {'message':'Evidence inspected','path':'evidence','line':1}
print(json.dumps({'protocol_version':request['protocol_version'],'reason':'Evidence inspected','findings':[finding],'usage':usage}))
",
    );
    fs::set_permissions(root.path().join("tool"), fs::Permissions::from_mode(0o755)).unwrap();
    write(
        root.path(),
        ".please/adapters/first/adapter.toml",
        "command = './tool'\ntimeout_seconds = 5\n",
    );
    let result = execute(root.path());
    assert_eq!(result.token_usage, Some(14));
    let mut found = Vec::new();
    keys(&serde_json::to_value(&result).unwrap(), &mut found);
    assert!(
        !found
            .iter()
            .any(|key| ["cost", "price", "budget", "quota", "currency"]
                .iter()
                .any(|word| key.contains(word))),
        "{found:?}"
    );
}
#[test]
fn completed_fail_and_error_respect_review_blocking() {
    let root = fixture();
    tool(root.path());
    adapter(root.path(), "first", "fail", "");
    review(root.path(), "a", "first", "check");
    let path = root.path().join(".please/rules/reviews/a/rule.toml");
    fs::write(
        &path,
        fs::read_to_string(&path)
            .unwrap()
            .replace("description =", "blocking = false\ndescription ="),
    )
    .unwrap();
    assert_eq!(execute(root.path()).overall, Status::Pass);
    for mode in ["error", "nonzero", "malformed", "timeout"] {
        adapter(root.path(), "first", mode, "");
        let result = execute(root.path());
        assert_eq!(result.overall, Status::Pass);
        assert_eq!(
            result
                .results
                .iter()
                .find(|r| r.kind == "review")
                .unwrap()
                .status,
            Status::Error
        );
    }
    fs::write(
        &path,
        fs::read_to_string(&path)
            .unwrap()
            .replace("blocking = false", "blocking = true"),
    )
    .unwrap();
    assert_eq!(execute(root.path()).overall, Status::Error);
}

fn unsupported_versions() -> Vec<serde_json::Value> {
    vec![
        serde_json::json!(true),
        serde_json::json!(-1),
        serde_json::json!(0),
        serde_json::json!(2),
        serde_json::json!("1"),
        serde_json::Value::Null,
    ]
}

#[test]
fn protocol_versions_and_complete_coverage_fail_closed_while_usage_is_tolerant() {
    // @verifies REQ-0122: zero, negative and nonnumeric counters remain unavailable.
    // @verifies REQ-0132: invalid and inconsistent usage counters leave the successful verdict unchanged.
    for mode in [
        "wrong-version",
        "zero-version",
        "boolean-version",
        "negative-version",
        "string-version",
        "float-version",
        "missing-version",
        "legacy-envelope",
        "status-field",
        "id-field",
        "blank-explanation",
        "long-explanation",
        "missing-path",
        "bad-usage",
        "zero-usage",
        "fenced",
        "valid-usage",
        "explanation",
    ] {
        let root = fixture();
        write(
            root.path(),
            "tool",
            r"#!/usr/bin/env python3
import json, sys
request = json.load(sys.stdin)
mode = sys.argv[1]
r = {'reason':'Evidence inspected', 'findings':[{'message':'Evidence', 'path':'evidence', 'line':1}]}
response = dict(r, protocol_version=1)
if mode == 'wrong-version': response['protocol_version'] = 2
if mode == 'zero-version': response['protocol_version'] = 0
if mode == 'boolean-version': response['protocol_version'] = True
if mode == 'negative-version': response['protocol_version'] = -1
if mode == 'string-version': response['protocol_version'] = '0'
if mode == 'float-version': response['protocol_version'] = 1.0
if mode == 'missing-version': del response['protocol_version']
if mode == 'legacy-envelope': response = {'protocol_version':1, 'reviews':[dict(r, id=request['reviews'][0]['id'], status='PASS')]}
if mode == 'status-field': response['status'] = 'PASS'
if mode == 'id-field': response['id'] = request['reviews'][0]['id']
if mode == 'blank-explanation': response['explanation'] = '  '
if mode == 'long-explanation': response['explanation'] = 'x' * 8001
if mode == 'explanation': response['explanation'] = 'First line\nSecond line'
if mode == 'missing-path': del r['findings'][0]['path']
if mode in ['bad-usage', 'valid-usage']:
    response['usage'] = {'input_tokens':10,'cached_input_tokens':11 if mode == 'bad-usage' else 3,'output_tokens':4}
if mode == 'zero-usage':
    response['usage'] = {'input_tokens':0,'cached_input_tokens':-1,'output_tokens':'many','reasoning_output_tokens':None}
if mode == 'fenced': print('```json\n' + json.dumps(response) + '\n```')
else: print(json.dumps(response))
",
        );
        fs::set_permissions(root.path().join("tool"), fs::Permissions::from_mode(0o755)).unwrap();
        write(
            root.path(),
            ".please/adapters/first/adapter.toml",
            &format!("command = './tool'\nargs = [{mode:?}]\ntimeout_seconds = 5\n"),
        );
        review(root.path(), "a", "first", "check");
        let result = execute(root.path());
        support::assert_report_contract(&serde_json::to_value(&result).unwrap());
        assert_eq!(
            result.overall,
            if matches!(
                mode,
                "valid-usage" | "bad-usage" | "zero-usage" | "explanation"
            ) {
                Status::Pass
            } else {
                Status::Error
            },
            "{mode}: {:?}",
            result.results
        );
        if mode == "explanation" {
            let item = result.results.iter().find(|r| r.kind == "review").unwrap();
            assert_eq!(item.explanation.as_deref(), Some("First line\nSecond line"));
        }
        if mode == "zero-usage" {
            assert_eq!(result.token_usage, None);
            assert_eq!(result.adapter_usage, None);
        }
        if mode == "bad-usage" {
            assert_eq!(result.token_usage, Some(14));
        }
        if mode == "valid-usage" {
            assert_eq!(result.token_usage, Some(14));
            assert_eq!(
                report::read(root.path())
                    .unwrap()
                    .adapter_usage
                    .unwrap()
                    .cached_input_tokens,
                Some(3)
            );
        }
    }
}

#[test]
// @verifies REQ-0225: opaque mixed JSON values reach the adapter and non-JSON values are rejected.
// @verifies REQ-0226: review keys replace adapter keys and nested tables without changing unrelated keys.
fn structured_parameters_merge_per_review_without_changing_adapter_definition() {
    let root = fixture();
    support::write_default_adapter(
        root.path(),
        "command = 'python3'\nargs = ['tool.py']\ntimeout_seconds = 5\n[parameters]\nvariant = 'quick'\nretained = [1, true, 'text']\n[parameters.tools]\nread = true\nsearch = true\n",
    );
    for id in ["a", "b"] {
        write(
            root.path(),
            &format!(".please/rules/reviews/{id}/rule.toml"),
            &format!(
                "id = {id:?}\ndescription = 'Inspect evidence'\nrun_at = ['check']\n[review]\nprompt = 'prompt.md'\n{}",
                if id == "a" {
                    "[review.parameters]\nvariant = 'careful'\n[review.parameters.tools]\nread = false\n"
                } else {
                    ""
                }
            ),
        );
        write(
            root.path(),
            &format!(".please/rules/reviews/{id}/prompt.md"),
            "Inspect evidence\n",
        );
    }
    write(
        root.path(),
        "tool.py",
        r"import json, sys
request = json.load(sys.stdin)
assert request['protocol_version'] == 1
assert request['execution_point'] == 'check'
assert request['input']['files']
assert len(request['reviews']) == 1
for review in request['reviews']:
    p = review['parameters']
    assert p['retained'] == [1, True, 'text']
    assert p['variant'] == ('careful' if review['id'] == 'a' else 'quick')
    assert p['tools'] == ({'read':False} if review['id'] == 'a' else {'read':True,'search':True})
print(json.dumps({'protocol_version':1, 'reason':'Parameters delivered', 'findings':[{'message':'Evidence','path':'evidence','line':1}]}))
",
    );
    let project = config::load(root.path()).unwrap();
    assert_eq!(
        planner::build(&project, Some("check"), false)
            .unwrap()
            .plan
            .planned_model_calls,
        2
    );
    assert_eq!(execute(root.path()).overall, Status::Pass);
    assert_eq!(
        config::load(root.path()).unwrap().adapters["default"].parameters["tools"]["search"],
        true
    );
    for value in ["nan", "inf", "2026-01-01"] {
        write(
            root.path(),
            ".please/adapters/default/adapter.toml",
            &format!(
                "command = 'fake-adapter'\ntimeout_seconds = 1\n[parameters]\ninvalid = {value}\n"
            ),
        );
        assert!(config::load(root.path()).is_err(), "{value}");
    }
}

#[test]
// @verifies REQ-0290: initialization provides no adapter profile or default adapter.
fn init_has_no_adapter_and_selected_reviews_require_explicit_configuration() {
    // @verifies REQ-0215: a selected review without an adapter blocks execution; disabled and unselected reviews need none.
    // @verifies REQ-0124: initialization supplies no adapter and selected reviews need an explicit adapter.
    let root = fixture();
    assert!(
        !root
            .path()
            .join(".please/adapters/default/adapter.toml")
            .exists()
    );
    assert!(config::load(root.path()).unwrap().adapters.is_empty());
    support::check(root.path(), "must-not-start", &["check"], "touch executed");
    write(
        root.path(),
        ".please/rules/reviews/a/rule.toml",
        "id = 'a'\ndescription = 'Inspect evidence'\nrun_at = ['check']\n[review]\nprompt = 'prompt.md'\n",
    );
    write(
        root.path(),
        ".please/rules/reviews/a/prompt.md",
        "Inspect evidence\n",
    );
    let project = config::load(root.path()).unwrap();
    let plan = planner::build(&project, Some("check"), false).unwrap().plan;
    assert!(!plan.executable());
    assert!(
        plan.blocking_reasons
            .iter()
            .any(|r| r.contains("no adapter profile configured"))
    );
    assert_eq!(execute(root.path()).overall, Status::Error);
    assert!(!root.path().join("executed").exists());
    assert!(
        planner::build(&project, Some("pre-push"), false)
            .unwrap()
            .plan
            .executable()
    );
    write(
        root.path(),
        ".please/rules/reviews/a/rule.toml",
        "id = 'a'\ndescription = 'Inspect evidence'\nenabled = false\nrun_at = ['check']\n[review]\nprompt = 'prompt.md'\n",
    );
    assert!(
        planner::build(&config::load(root.path()).unwrap(), Some("check"), false)
            .unwrap()
            .plan
            .executable()
    );
}

#[test]
fn fixture_adapter_runs_from_supporting_adapter_directory() {
    let root = fixture();
    write(
        root.path(),
        ".please/adapters/dummy/dummy.py",
        include_str!("fixtures/dummy_adapter.py"),
    );
    // This supporting file must never be recursively interpreted as an adapter.
    write(
        root.path(),
        ".please/adapters/dummy/data.toml",
        "not an adapter definition",
    );
    write(
        root.path(),
        ".please/adapters/dummy/adapter.toml",
        "command = 'python3'\nargs = ['.please/adapters/dummy/dummy.py']\ntimeout_seconds = 5\n",
    );
    review(root.path(), "a", "dummy", "check");
    let result = execute(root.path());
    assert_eq!(result.overall, Status::Error);
    assert!(result.results[0].reason.contains("not 0 or 1"));
    assert!(
        result.results[0]
            .stderr
            .as_ref()
            .is_some_and(|c| c.text.contains("Fixture adapter performed no assessment"))
    );
    assert!(result.results[0].findings.is_empty());
}

#[test]
// @verifies REQ-0216: unknown adapter profile names fail configuration loading even on disabled reviews.
fn unknown_named_references_are_rejected_even_for_disabled_reviews() {
    let root = fixture();
    review(root.path(), "a", "missing", "check");
    let path = root.path().join(".please/rules/reviews/a/rule.toml");
    for disabled in [false, true] {
        if disabled {
            let text = fs::read_to_string(&path).unwrap();
            fs::write(
                &path,
                text.replace("description =", "enabled = false\ndescription ="),
            )
            .unwrap();
        }
        let error = format!("{:#}", config::load(root.path()).unwrap_err());
        assert!(
            error.contains("unknown adapter profile") && error.contains("missing"),
            "{error}"
        );
    }
}

#[test]
// @verifies REQ-0217: adapters require a nonempty command and a timeout within the contract bounds.
fn adapter_command_and_timeout_are_required_and_bounded() {
    let root = fixture();
    review(root.path(), "a", "first", "check");
    let path = root.path().join(".please/adapters/first/adapter.toml");
    for invalid in [
        "timeout_seconds = 1\n",
        "command = ''\ntimeout_seconds = 1\n",
        "command = 'fake-adapter'\n",
        "command = 'fake-adapter'\ntimeout_seconds = -1\n",
        "command = 'fake-adapter'\ntimeout_seconds = 3601\n",
        "command = 'fake-adapter'\ntimeout_seconds = '1'\n",
    ] {
        write(root.path(), ".please/adapters/first/adapter.toml", invalid);
        assert!(config::load(root.path()).is_err(), "accepted {invalid}");
    }
    for timeout in [0, 1, 3600] {
        support::write_fixture(
            &path,
            format!("command = 'fake-adapter'\ntimeout_seconds = {timeout}\n"),
        )
        .unwrap();
        let project = config::load(root.path()).unwrap();
        assert_eq!(project.adapters["first"].timeout_seconds, timeout);
    }
}
