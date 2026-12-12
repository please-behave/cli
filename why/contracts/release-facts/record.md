# Release fact command

Run `please record release --gateway-url <URL> --version <version> [--commit <sha>]`
from the root of the Git working tree. The command reports a fact without
running verification, reading a report or creating a release.

The version must satisfy the gateway's request schema and is sent as supplied,
including whitespace and case. An explicit commit must be 40 or 64 ASCII
hexadecimal characters. It is sent as supplied and need not exist in the local
clone. Otherwise, the command resolves the commit at `HEAD` and requires it to
exist.

The command uses the [gateway origin, repository identity and authentication
rules](../report/document.md#publishing-evidence) shared by `publish` and
`register`. It uses GitHub OIDC, requires `id-token: write` and sends one
bearer-authenticated POST with `repository`, `version`
and `commit` to `/v1/facts/releases` under the
[public gateway contract](https://github.com/please-behave/gateway/blob/main/why/contracts/ingest/release-fact.md).
The gateway path declares the wire version.

| Gateway status | Receipt outcome | Diagnostic | Exit status |
| --- | --- | --- | --- |
| 201 | `created` | Release recorded. | 0 |
| 200 | `unchanged` | Release already known. | 0 |
| 409 | `conflict` | Release version conflicts with a recorded commit. | 2 |

The receipt must be a JSON object of at most 1 KiB with exactly the documented outcome field.
An absent, malformed or inconsistent receipt fails with exit status 2.
Invalid arguments, an unresolved `HEAD` when required, missing configuration
or credentials, gateway rejection and transport failures also exit 2.
Gateway rejections and transport failures have distinct diagnostics that end
with the [diagnostic suffix](#diagnostic-suffix). The
command follows no redirects and diagnostics omit credentials, response
bodies and URL details beyond the origin.

## Diagnostic suffix

Every diagnostic of `please publish`, `please register` and `please record`
that results from an exchange with the gateway ends with ` (reason=<code>)` or
` (reason=<code> request_id=<uuid>)`. The sentence in front of it and the exit
status do not change. Outcomes that the receipt reports for single items and
errors that arise before a request is sent carry no suffix. The Action parses
this text format.

The code is the value of the response header `X-Reason` when the response
carries exactly one such header and its value consists of lowercase letters,
digits and underscores, starts with a letter and has at most 64 characters.
Otherwise the CLI uses its own code:

| Code | Cause |
| --- | --- |
| `gateway_unreachable` | No answer or an unreadable answer. |
| `unauthorized` | Status 401. |
| `gateway_rejected` | Any other 4xx status. |
| `invalid_receipt` | An answer that the receipt validation refuses. |
| `gateway_error` | Any other status. |

The suffix adds `request_id` only when the response carries exactly one
`X-Request-Id` that is a UUID in hyphenated hexadecimal form. A transport failure
has no request ID. Nothing else from a response is echoed.
