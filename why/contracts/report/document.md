# Report document and lifecycle

Producer: Please Behave execution. Consumers: `please status`, `please publish` and tools reading
saved verification evidence. [api.yaml](api.yaml) identifies this API and its
requirements. [report.schema.json](report.schema.json) defines structure, types
and permitted values, including the [snapshot](snapshot.md). The embedded `plan`
references the prepared form of the independent [Execution Plan API](../plan/api.yaml).
A diagnostic preview is not a report plan.

## Persistence and compatibility

Reports live in `.please/reports/<number>.json` in the consuming project. After
executing its Rules, a run atomically saves its result as a new report with the
next higher number, including FAIL, ERROR, cancelled and blocked outcomes. The
number is the report's file name and part of no document; it starts at 1, rises
with every saved report and is never reused while a newer report exists.
Concurrent runs receive distinct numbers. The run's summary line names the number;
the path follows from it. An empty selection can also produce a report; its PASS establishes no Rule
evaluation. Invalid configuration and plan-only previews save no report, take no
number and leave saved reports unchanged. Failure to save is an execution error;
an older report is not evidence for that failed write.

After saving, only the newest `report.retain_runs` reports, counting the one
just saved, are kept; older files are removed and numbering continues. Removal
failures never fail the run. The setting's default and permitted values are
defined by the [configuration schema](../configuration/project.schema.json).
Report retention is independent of run-context retention: a report holds its
own plan and [snapshot](snapshot.md) and does not reference the run context,
which can be removed earlier or later. Reports are local, unsigned evidence, not tamper-proof
attestations. Keep them out of version control and do not print credentials.
The report directory must be local rather than a symlink to another directory.

New reports carry this API's compatibility version in `schema_version`. Readers
accept only that version; unsupported versions and non-integer JSON version
representations are rejected without retry or fallback. The embedded
`plan_schema_version` is validated independently. Snapshot has no separate version.
Compatibility follows [DEC-0026](../../decisions/DEC-0026.yaml), independently of
CLI release numbers. Unknown structural fields are rejected; arbitrary adapter profile
parameter keys in the embedded plan remain data. Older reports can omit
`checks_only` (false) and usage metadata (unavailable). Absent optional result
metadata means no explanation or dependency blocker and no configuration error.
The reader limits the report file to 128 MiB.

## Identity and evidence

`timestamp` records the instant of the run in RFC 3339 UTC with a `Z` suffix.
Readers also accept `+00:00` in existing reports of the supported version.
The `please status` header displays valid timestamps in the viewer's local time
zone. Machine-readable representations preserve the stored instant and its
precision. The shared convention is defined in
[why:DEC-0027](https://github.com/please-behave/why/blob/main/why/decisions/DEC-0027.yaml).

`repository` is the canonical absolute repository root and must match the
repository where the report is read.
`project` preserves the configured project label. The report has no run-level
adapter: one run can use several adapter profiles, and an adapter profile is a
configured adapter call whose AI service or model Please Behave does not know.
Declarations and imported provenance are retained in the saved plan.

The saved `snapshot` identifies evaluated inputs. Plan input HEAD, fingerprint
and completeness must agree with it; the plan and report also agree on
`checks_only`. `git_summary` is captured orientation text about the run's Git
state. It is not a freshness comparison or a stable machine-readable summary.
`max_display_files` retains the configured bound for changed-path presentation.

`results` contains one result per scheduled Rule, including selected Rules left
NOT_RUN or CANCELLED. Checks precede reviews, each in canonical ID order rather
than completion order. Integrity results are additional evidence. Run-scoped IDs,
kinds and enforcement must agree with the saved plan; required IDs are
unique and match its scheduled Rules. Disabled and omitted Rules have no result.
Both omission reasons defined by the Plan API are valid in saved reports.
Selection, labels, omitted reviews, required IDs and mode shown by status come
from this saved plan rather than today's configuration.

Each result also copies optional `rule_metadata` from its scheduled Rule in the
saved plan. Integrity results have no rule metadata. Older reports may omit it
in both places and remain readable and eligible for publishing.

Each result's `duration_ms` measures its elapsed execution time; a review duration
belongs to that review's adapter call. `reason` explains its outcome, with optional
longer `explanation` and structured findings for review verdicts. `exit_code` is
present when available and absent or null otherwise, including signal termination.
A review result whose adapter call was made carries `adapter`, the ID of the
named adapter profile that produced it, matching the adapter profile of that review in
the saved plan. Reviews that made no adapter call (NOT_RUN, configuration errors,
input changed before the call) and non-review results omit `adapter`. Previously
saved results also omit it for calls that used an unnamed default profile.
A source finding identifies a repository-relative path and optional source line.
At `commit-msg`, a line without a path cites the saved commit message; a report
with such evidence must contain that message in its plan. Review evidence and
summary obligations are defined by the [Adapter Response](../adapter/response.md).
Grounded citations do not prove the adapter's reasoning correct.

Please-generated results use kind `integrity` and reserved IDs `please-plan`,
`please-snapshot`, `please-tree-stability` and `please-commit-message-stability`.
Their errors stay visible even when no Rule failed. They do not replace a
scheduled Rule's result.

## Status and enforcement

PASS means a completed successful evaluation; FAIL means a completed violation;
ERROR means execution or validation could not establish a valid verdict.
NOT_RUN means selected but unstarted, with a reason; CANCELLED identifies a
started check interrupted by termination, retaining elapsed time and available
partial output. Check exit statuses determine their verdict: 0 is PASS, 1 is FAIL,
and other statuses or signal termination are ERROR.

Checks are blocking. A review's configured `blocking` flag governs ordinary
FAIL/ERROR enforcement, while `configuration_error` marks a review ERROR that
prevents success even for an advisory review. Advisory FAIL and ordinary ERROR
remain visible and can coexist with overall PASS. Configuration and integrity
errors cannot permit PASS. A blocked plan or incomplete input cannot pass.

A dependency skip is NOT_RUN with `blocked_by` naming the immediate selected
check prerequisite whose outcome was not PASS. It has zero execution duration and no
exit code, findings or captured output. The prerequisite must be a declared
dependency; blocker chains must exist and be acyclic. Such skips inherit the
originating outcome instead of independently changing it. Fail-fast leaves
unstarted Rules NOT_RUN with an explicit reason and no output. Check-phase
gating leaves reviews NOT_RUN with the gating reason.

Overall ERROR takes precedence when an error prevents success; otherwise blocking
FAIL takes precedence. Remaining unexecuted or cancelled required work makes
the outcome ERROR, except dependency skips governed by their originating outcome.
For checks-only reports, selected reviews are NOT_RUN by request and excluded
from the overall calculation, with no adapter usage. A checks-only PASS covers
checks alone. `overall` must equal the outcome derived from these results.

## Captured output and usage

`stdout` and `stderr` retain each process stream's first 64 KiB, total byte count
and truncation indicator. Captured text is decoded for display; byte counts refer
to process output, not JSON string length. A missing/null capture means no capture
is available. Retained output is not automatically redacted; terminal presentation
sanitizes untrusted text. `please status --details` makes retained output and
findings available without running an adapter again.

`adapter_usage` holds available counters summed across all adapter calls. A
counter is unavailable if any call did not report it as a positive number.
Unavailable values remain null or absent, never a fabricated zero or partial sum.
Cached input, cache writes and reasoning counters are subsets and are not added
again. `token_usage` is input plus output when both are available and the total
is representable. These are AI provider claims, not billing, remaining quota,
monetary estimates or a token budget. Missing telemetry does not invalidate an
otherwise valid verdict.

## Reading and status

Readers reject corrupt, unsupported, internally inconsistent and foreign reports.
Structural schema validation does not replace cross-field, plan/result, dependency
and repository checks. A rejected report is an error, never valid evidence.
When checking a result against its scheduled rule, the reader compares their
[versions numerically](../configuration/rule.md#rule-version).
`status` performs no Rule execution and shows the report with the highest number,
or the one selected with `--report <number>`, naming its number. It evaluates
[freshness](snapshot.md) of the shown report against that report's saved input.
A missing report, including a requested number that is not saved, exits 3; an unreadable or invalid one exits 2.
A CURRENT report preserves its saved outcome's exit code (PASS 0, FAIL 1, ERROR 2).
STALE exits 1; UNKNOWN exits 2 and takes precedence over known differences or an
otherwise successful saved outcome. Freshness does not rewrite the saved verdict.

## Publishing evidence

`please publish` reads the newest report using the same selection and freshness
check as `please status` ([REQ-0342](../../requirements/REQ-0342.yaml),
[REQ-0238](../../requirements/REQ-0238.yaml)). Explicit publication requires
CURRENT and, except for `pre-commit` and `commit-msg`, a saved HEAD.

For points listed in [`publish.run_at`](../configuration/project.md#publish-settings),
`please run` attempts delivery from its own report in the same process
before exiting. Both paths can deliver unsuccessful runs. Explicitly
publishing an eligible report again creates a second attestation.

The [gateway ingest contract](https://github.com/please-behave/gateway/tree/main/why/contracts/ingest)
defines the attestation. The projection uses the report's `schema_version`,
the plan's execution point as the sole `execution_points` entry, and
`overall`. The projection omits `commit` at `pre-commit` and `commit-msg`
because the commit is still being created. At other points it uses
`snapshot.head` when available. It includes `agent` when `PLEASE_AGENT`
contains 1 to 256 Unicode characters without NUL, and `context` when
`PLEASE_CONTEXT` contains 1 to 128 Unicode characters without NUL, at every
execution point. Invalid values are omitted. Each result, including an
integrity result, contributes its `id`, `kind` and `status`, and its
`duration_ms` when the saved value is within the gateway's bound of 0 to
86,400,000 milliseconds; a larger value is omitted. A non-blocking
review's FAIL or ERROR maps to WARN and CANCELLED maps to NOT_RUN. All other
statuses pass through. The projection excludes the local repository path and
all captured output, messages, findings and explanations.

Automatic attestation delivery from a managed Git-hook invocation includes
that run's UUID as `run_id`. Direct runs and explicit publication omit the
field. The UUID is separate from the result IDs.

When saved `rule_metadata` supplies a rule identity that fits the gateway's
field bounds, the result also includes `rule` with `source`, `path` and the
source-local `id`. The publisher includes `version` and `digest` together when
both are saved. Results without a publishable identity omit `rule`, including
integrity results, results from sources such as local paths or file URLs, and
results from older reports without rule metadata. The result's own `id` is
still the run-scoped ID.

When the saved plan records bound Rule Sets, the attestation includes
`rule_sets` with each saved `source`, `path`, `id` and `version`, and the
saved run's point in each entry's `execution_points` array. Reports without
recorded bindings, including older reports, omit `rule_sets`. Publication fails
if the saved bindings exceed the gateway's limit of 100 entries or its limit of
256 characters per source or path. This optional field retains the
attestation's format version.

The repository identity is the configured override or the host and path from
Git's fetch URL for `origin`. Derivation from the URL lowercases the hostname
and removes the transport scheme, user information, port, URL query and
fragment, surrounding path slashes and a terminal `.git`. SCP-style locations
are supported. A local origin requires an override. Both delivery paths
lowercase the host and path, including with an override. Runs use that
same identity for local rule metadata and its digest.
If a saved report records a different source for a local rule, explicit
publication requires a new run to capture matching metadata.

`please publish` takes the gateway origin from `--gateway-url <URL>` or, if
the flag is absent, from `PLEASE_GATEWAY_URL`. Automatic delivery reads
`PLEASE_GATEWAY_URL`. The value must be an HTTP or HTTPS origin with an
optional port and trailing slash. Credentials, paths other than `/`, queries
and fragments are invalid. Output, diagnostics and saved reports never include
credentials or any part of the gateway address.

Delivery uses a single POST to `/v1/attestations` with bearer authorization.
Automatic delivery reads the key from `PLEASE_GATEWAY_KEY`. The key stays
out of check and adapter environments, reports, output and logs.
Explicit publication uses GitHub OIDC and requests a token over HTTPS from
`ACTIONS_ID_TOKEN_REQUEST_URL` with bearer authorization from
`ACTIONS_ID_TOKEN_REQUEST_TOKEN`. The request has a timeout and follows no
redirects. Its audience is the lowercase gateway scheme and authority, with
any explicit port and no trailing slash. If either environment variable is
missing or empty, the error names the variable and the workflow permission
`id-token: write`.
Neither the workflow request credential nor the returned token is exposed
in diagnostics or logs.

Delivery succeeds on HTTP 201 and on HTTP 202, with which the gateway accepts
an attestation that it passes on to the ledger later
([why:DEC-0078](https://github.com/please-behave/why/blob/main/why/decisions/DEC-0078.yaml)).
For 202, explicit publication says so instead of its usual message, and
automatic delivery prints it as one line on standard error. Neither is a
warning or claims that the ledger stored the attestation. Delivery reports
credential rejection, rate limiting, document rejection, other gateway
responses and transport failures distinctly, each ending with the [diagnostic
suffix](../release-facts/record.md#diagnostic-suffix). A request without a
response names its cause before the suffix, such as a refused connection, a
rejected TLS certificate or a timeout, and never echoes the underlying error
text. Both paths preserve the report and its verdict and follow no redirects.
Automatic delivery uses a 30-second timeout per request. Requests are repeated
only as [`retry_seconds`](../configuration/project.md#repeating-deliveries)
configures. A
missing origin or credential, a rejected request or a transport failure
produces a warning and preserves the run's exit status.

## Linking hook runs to commits

When `publish.run_at` includes `pre-commit` or `commit-msg`, `please sync`
installs managed sections in `post-commit`, `post-merge` and `post-rewrite`
and a reporting section in `pre-push`, also when no rule runs at `pre-push`.
These sections never block Git: a failure warns and the hook exits 0.

Each `pre-commit` and `commit-msg` run stays pending in the current worktree's
Git directory with the commit that was HEAD when it ran; the 100 most recent
are kept. Runs of failed attempts stay pending too. The hooks below change
only local state in the clone's common Git directory, which keeps the run IDs
of the 1,000 most recently assigned commits, also after a push. They contact
no gateway and do not start Please Behave when nothing is pending or assigned.

- `post-commit` assigns the runs pending on the new commit's first parent to
  the new commit.
- `post-merge` does the same when the merge created a merge commit, so the
  merge's `commit-msg` run belongs to the merge commit. When the merge
  fast-forwarded `HEAD`, also in `git pull --rebase` without local commits,
  it moves the recorded HEAD of the runs pending on the old `HEAD` to the new
  one, so the runs of a blocked attempt reach the next commit. A checkout or
  a reset moves no runs.
- `post-rewrite` maps each old and new commit. An amend assigns the runs
  pending on the old commit to the new one; a rebase moves their recorded
  HEAD, so the runs of a blocked attempt reach the next commit. Runs assigned
  to the old commit move to the new one, merged in order for a squash and
  limited to the 100 newest. A pair whose new commit is already reachable
  from a remote-tracking reference is ignored.

At `pre-push`, after verification lets the push through, the CLI sends one
[push record](https://github.com/please-behave/gateway/blob/main/why/contracts/ingest/push.md)
with the normalized repository, the ID of the `pre-push` verification run
when there is one, the updated references from the hook input (a created
reference has a null `old`) and the 100 newest outgoing commits, parents
first, each with its run IDs. The record carries at most 1,000 run IDs and
keeps those of the newest commits. `truncated` is true when more commits or
more than 20 references were outgoing. A push without outgoing commits sends
nothing. Delivery uses the same API key, gateway origin, 30-second timeout and
repetition as automatic attestation delivery and only warns on failure. The CLI sends no commit links.
