# Configuration discovery and validation

Producer: the project author or an explicitly imported source author. Consumer:
Please Behave. [api.yaml](api.yaml) identifies the Governance Configuration API;
[project configuration](project.md) defines its local project entry point.
Configuration documents, Rule implementations and supporting resources serve
different purposes even when stored beside one another.

## Local discovery

Configuration lives under the lowercase `.please/` directory at the Git
working-tree root. Commands that operate on a project require that root. The
`format` in `.please/config.toml` selects the local layout. An absent format
selects version 1. Mixing layouts fails and identifies an incompatible path.

| Document | Format 2 location | Format 1 location |
| --- | --- | --- |
| Project | `.please/config.toml` | `.please/config.toml` |
| Adapter profile | `.please/adapters/<name>/adapter.toml` | `.please/adapters/<name>.toml` |
| Default selection | `default_adapter` in `.please/config.toml` | `.please/adapter.toml` |
| Check | `.please/rules/checks/<id>/rule.toml` | `.please/checks/<id>/rule.toml` |
| Review | `.please/rules/reviews/<id>/rule.toml` | `.please/reviews/<id>/rule.toml` |
| Rule Set | `.please/rulesets/<id>/ruleset.toml` | `.please/rule-sets/<id>.toml` |

The project document is required. Each entry under `checks/`, `reviews/` and
the format 2 adapter and Rule Set collections is a directory containing its
fixed-name definition. Format 2 Rule Sets refer to member directories relative
to the repository root, using the same reference syntax as imports. A
registered format 2 Rule Set has its own `ruleset.yaml` beside its definition.
Format 1 Rule Sets reference local IDs and share the sibling `ruleset.yaml`
for registration. Format 1 adapter directories can contain supporting data.
Discovery does not recurse into support files or read other tool configuration
as governance documents.

Explicit Git imports select source directories under the
[external Rule Set reference](https://github.com/please-behave/docs/blob/main/src/external-rule-sets.md).
Each selected directory defines exactly one Rule Set in its `ruleset.toml`,
with optional named adapter profiles in `adapters/*.toml` beside it. Named
profile packages follow the
[independent adapter profile import reference](https://github.com/please-behave/docs/blob/main/src/external-rule-sets.md#independent-profile-packages).
Imports do not extend local discovery.

## Document headers

The Governance Configuration API defines top-level `kind` and `format`.
`kind` is the exact string for the document type.

| Document | Kind |
| --- | --- |
| Project | `please-behave/project` |
| Adapter profile | `please-behave/adapter` |
| Rule | `please-behave/rule` |
| Rule Set | `please-behave/rule-set` |

The project and every local definition in the format 2 layout must supply
both keys and declare the integer `format = 2`. Version 1 projects and imported
definitions may omit the header. Any declared kind must match its document and
any declared format must be a supported integer, currently 1 or 2. A
non-project header neither selects a layout nor changes the owner-assigned
version of a Rule or Rule Set. Invalid headers identify the source document.
[DEC-0040](../../decisions/DEC-0040.yaml) records the compatibility window.
`please init` generates format 2.

## Rule Set display names

Local and imported Rule Sets may declare a `name` TOML string. It must contain
1 to 80 Unicode characters, with no control characters or surrounding whitespace,
using the same bounds as a [Rule's display label](rule.md#identity-and-labels).
An omitted name leaves only the technical ID available as a label. Invalid names
fail configuration validation. Names are display labels only and have no effect
on identities, references, selection, ordering, execution or canonical rule
digests.

## Rule Set versions

Local and imported Rule Sets may declare a `version` using the
[Rule version syntax](rule.md#rule-version). Loading retains a valid version and
rejects an invalid version. Registration requires a version.

## Documents and safe resources

Governance documents are TOML encoded as UTF-8. Each metadata document is bounded
to 64 KiB. Each scanned directory is bounded to 256 entries and the combined local
Rule definitions to 256 Rules; limits cannot be bypassed by adding another directory.
Required text is nonblank and contains no NUL. TOML syntax and type errors,
duplicate keys, unknown fields, duplicate identities, invalid references and
unsafe resources fail validation, including in disabled Rules. Identity uniqueness
is checked when the configuration is loaded, within the source scope (the local
project or one import binding) and independent of the rules a run selects;
import bindings stay separate. Rule Set IDs are independent of Rule IDs.

Configuration directories and definitions reject symlink traversal and must stay
within their source boundary. Review prompt resources are resolved without
following symlink components. A review prompt is a
Markdown filename directly inside its Rule directory, not an absolute path,
parent traversal or a path containing separators. Existing prompt resources
must be regular files, not symlinks or special files.

A missing implementation file or prompt is an execution prerequisite, not a
structural exemption: unsafe prompt names and existing prompt resource kinds are
rejected while loading, but absence becomes an error only for an enabled Rule
selected by that run.
Inactive Rules need no runtime implementation. A selected review's missing prompt
is a configuration error that prevents success even when the review is advisory.
Executables, credentials and adapter profile requirements are late provider
prerequisites, checked only when their Rule runs; they are ordinary ERROR and
no configuration error. Detailed Rule, adapter profile and import validation follows the
[configuration reference](https://github.com/please-behave/docs/blob/main/src/configuration.md).

## Validation and reconciliation

Loading and validation execute no check or adapter and change no Git
objects, index or configuration. `please sync` validates the configuration and
reconciles its declared external state after confirmation; `--yes` supplies
unattended confirmation. Hook requirements derive from effective assignments,
with each managed hook invoking its identically named execution point. Hook
reconciliation and import refresh are distinct from executing Rules. Offline plan
preview uses previously validated imports without fetching or reconciling state,
as defined by the [Execution Plan API](../plan/api.yaml).
