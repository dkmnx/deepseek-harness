# Slice 1 evidence

Status: **passed** against a running `dsh web` host and re-verified after review fixes.

## Implemented

- `/connect` bootstrap: one `GET` with `interactions=answer`, redirects disabled, signed cookie,
  relative `Location` resolved against the host origin. Connection, read, and write timeouts are 15 s.
- Unary RPC on `/api/<endpoint>`: `client-request` envelope, initiator-minted `rpcId`, echoed
  response, `{args}` keyed by the business parameter name, `ok`/`error` unwrapping with mismatch and
  malformed-envelope checks.
- `/api/remote.mux`: `open`/`item`/`end`/`cancel` client frames; `item`/`error`/`end` host frames;
  one stream id per open; HTTP upgrade status classified (`403` halts, other failures retry).
- `$events`: open with `{args:{}}`, require `ready`, read `host.home`, keep the socket for later
  streams. Socket close or stream error closes the socket, re-runs `/connect`, and reopens `$events`.
- Failure policy: `/connect` `401` halts with a token-required banner; `403` halts as refused; other
  `/connect` statuses halt as misconfiguration; transient failures retry with 500 ms → 10 s jitter.
- A failed `session/list` on a live socket re-bootstraps instead of blocking the read loop.
- Worker events wake the shell through the `Waker`, so banners and rows appear without input.
- Session list with a filter input bound through `on_edit`, sorted by `updatedAt`; rows show a
  shortened id (head and tail) plus the cwd basename.
- `--sessions` prints the list as JSON and exits, for headless verification.
- Scenes `list`, `filtered`, `session` (the reused timeline), and `auth`.

## Wire correction

The first real-host call failed with `gateway/arguments-invalid: missing "_request"`. Typert args
are keyed by the business method parameter name, so `session/list` needs `{"_request": {}}`, not
`{}`. The fake host rejects a missing `_request`, and `docs/wire-endpoints.md` records the keying
rule for `session/list` and `session/search`.

## Tests

```text
cargo test
running 13 tests (12 transport + 1 UI)
test transport::tests::...
test transport::tests::lists_sessions_without_a_socket ... ok
test transport::tests::rejected_token_stops_the_worker ... ok
test transport::tests::non_ready_first_item_retries ... ok
test transport::tests::malformed_frame_retries ... ok
test transport::tests::revoked_cookie_reruns_connect_and_halts ... ok
test transport::tests::duplicate_socket_409_is_retried ... ok
test transport::tests::list_failure_rebootstraps_with_a_live_socket ... ok
test transport::tests::rpc_id_mismatch_is_a_transport_error ... ok
test transport::tests::missing_result_ok_is_invalid ... ok
test transport::tests::transient_connect_status_retries_instead_of_halting ... ok
test ui_tests::typing_the_filter_updates_the_query ... ok
test result: ok. 13 passed
```

The token test uses an unreachable host and a sentinel token, then asserts the sentinel is absent
from both `Config` debug output and the emitted event.

## Real host

A `dsh web` host started on an OS-assigned port printed its tokenized URL. With that token and
origin, `cargo run -- --sessions` returned **265 sessions**. The JSON contained the host's real
session ids and paths, so none are reproduced here.

## Review

An independent review blocked on three points: a transport error string carried the tokenized URL,
the filter field was not bound to state, and a failed `session/list` stalled the generation. Each was
fixed with a regression test. The re-review approved with amendments; its remaining Major (a transient
`/connect` status halting the worker) is fixed and covered by the transient-status test.

## Check

```text
pwsh -NoProfile -File scripts/check.ps1
PASS rune-client: build, tests, list, timeline, auth, accessibility
```

The check builds, runs the tests, checks format and clippy, then renders the list, timeline, and
auth scenes and asserts their accessibility trees (fixture rows, prompt and assistant text,
`scroll-view`, token-required banner).

## Deferred and known limits

- `session/follow` journal stream and the transcript adapter.
- Composer send, approvals dock, uploads, search.
- TLS: `wss` hosts halt with a clear message; the socket client has no TLS feature yet.
- The local filter is a lowercased substring over `sessionId`, `cwd`, and parent id. Width and
  diacritic folding and multi-term matching wait for host search.
- The client does not answer waterfalls yet; an approval request waits while it is the only
  answering client.
- Two `ureq` majors are compiled: this crate uses 2 (blocking, redirects off), and `opencode-kit`
  pulls 3 for its own client. Consolidating is deferred.
