# Policy document

A policy is a `policy.toml` file with `kind = "please-behave/policy"`,
integer `format = 2` and a string `version` in `A.B` or `A.B.C` form.
It can live at any depth of the source repository outside Rule and Rule Set
directories and declared Rule shared paths. The
[schema](policy.schema.json) describes the parsed TOML in JSON form.

The required `classes` table maps class IDs to selectors. An `all` selector
uses only `type`. An `attribute` selector requires `name` and a nonempty
`values` list. A `repositories` selector requires a nonempty `repositories`
list of normalized Git repository identities.

The required `assignments` list may be empty. Every entry names a
`rule_set` by `source`, `path` and `id`, a nonempty list of declared
`classes`, and one or more `stages`. Each stage requires a UTC calendar
`date` and a string `minimum_version`. A date can be a `YYYY-MM-DD`
string or a TOML local date. Dates in an assignment must be unique, and the
minimum versions must stay the same or increase in date order.

The CLI validates the document and the default bounds from the
[ledger registration contract](https://github.com/please-behave/ledger/blob/main/why/contracts/ingest/policy-registration.md).
[Registration](../release-facts/registration.md#governance-policies) uses the
complete parsed document and compares the receipt to the ledger-compatible
digest.
