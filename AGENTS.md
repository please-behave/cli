# Working on Please Behave

## Why and changes

- Consult the central Why repository (https://github.com/please-behave/why) for purpose, principles and direction.
- README stays a concise entry point; the user documentation and examples live in the documentation repository (https://github.com/please-behave/docs), explain usage and never override the Why. Follow DEC-0026 for format versioning.

## Repository governor

Keep `.please/`, wrappers, hooks and governance workflows compatible with the published governor.

Using newly developed syntax or behavior in repository governance requires two separately agreed stages with a release boundary:

1. Implement, commit and push the product change using the existing governor.
2. Stop for the user to publish the release.
3. After publication Renovate bumps the governor pin. Only when the user authorizes the migration, update the affected configuration, then commit and push.

## Validation and hygiene

- Keep `Cargo.lock` current. Keep product tests in `tests/*.rs` and tooling tests beside their scripts. Rust tests launch processes through `support::command` to isolate the harness environment and must not change developer or global Git configuration.
- `pyrightconfig.json` is strict JSON and cannot carry comments, so the reasons for its three disabled checks live here: `reportAny` and `reportExplicitAny` because JSON, TOML and modules loaded by path are untyped by nature and annotating them only adds casts; `reportUnusedCallResult` because results such as the byte count of `write_text` or the output of a smoke step are irrelevant to the caller.
