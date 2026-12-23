# Policy assignment file

An assignment file holds the assignments and waivers of one Rule Set
(why:DEC-0071). It is located at `assignments/<id>/assignment.toml` in the
directory of a [`policy.toml`](policy.md) and belongs to that policy. The files
are optional. The directory name only organizes them: it does not have to equal
the Rule Set ID and does not change the registered document. The
[schema](policy-assignment.schema.json) describes the parsed TOML in JSON form.

```toml
kind = "please-behave/policy-assignment"
format = 2
rule_set = { source = "github.com/example-org/standards", path = "sets/security", id = "security" }

[[assignments]]
classes = ["governed"]
stages = [{ date = "2027-01-01", minimum_version = "2.1" }]

[[waivers]]
repository = "github.com/example-org/legacy-app"
reason = "Replaced by sample-app."
expires = "2027-05-01"
```

`rule_set` and a nonempty `assignments` list are required, `waivers` is
optional. The entries follow the policy document without repeating `rule_set`.
The file declares no classes; it names those of its `policy.toml`.

A Rule Set is declared in one place. Two assignment files of a policy cannot
name the same Rule Set, and `policy.toml` cannot have an assignment or a waiver
for a Rule Set that has an assignment file. An assignment file without a
committed `policy.toml` in the directory above `assignments` is invalid.

[Registration](../release-facts/registration.md#governance-policies) merges the
files into the policy document. The document bounds apply to the result, and the
same content in one file or in several gives the same digest. The gateway and
the ledger do not know the files.
