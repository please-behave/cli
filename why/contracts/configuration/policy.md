# Policy document

A policy is a `policy.toml` file with `kind = "please-behave/policy"` and
integer `format = 2`. An optional string `version` in `A.B` or `A.B.C` form has
no effect on what applies (why:DEC-0053).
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

The optional `waivers` list declares exceptions (why:DEC-0046). Every entry
requires a normalized `repository` identity, a `rule_set` by `source`, `path`
and `id`, a `reason` of 1 to 1,024 characters and an `expires` date in the form
of a stage date, which can also be a TOML local date. A document waives a
repository and Rule Set at most once. A waiver can name a Rule Set that no
assignment of its own document requires, because it applies to the
requirements of every policy the owner binds. An absent and an empty list
declare no waivers. The field is a compatible extension of format 2
(DEC-0026).

The CLI validates the document and the default bounds from the
[ledger registration contract](https://github.com/please-behave/ledger/blob/main/why/contracts/ingest/policy-registration.md).
[Assignment files](policy-assignment.md) can hold the assignments and waivers of
single Rule Sets.
[Registration](../release-facts/registration.md#governance-policies) uses the
complete document, including the content of these files, and compares the receipt to the ledger-compatible
digest.
