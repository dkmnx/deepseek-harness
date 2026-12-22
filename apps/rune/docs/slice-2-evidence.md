# Slice 2 evidence

Exit criteria: journal-stream rules, a live assistant tail that settles through the reused timeline,
host `session.search` with superseded-query cancellation, and the adapter's baseline translation.

## Delivered

| Item              | Where                                                                                                                                                                                                                     |
| ----------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Follow stream     | `src/transport/follow.rs` opens `session/follow` on its own socket with `{args:{request:{address, activate:true, assistantStream:true}}}` and classifies `snapshot`, `event`, `assistant-stream`, and the terminal frames |
| Journal rules     | `src/host.rs` applies a durable entry only at `cursor + 1`, drops duplicates, and reopens for a fresh snapshot on a hole                                                                                                  |
| Assistant fold    | `src/assistant_stream.rs` enforces revision continuity, dense chunk indexes, baseline adoption, settlement staging, and `abandoned` discard                                                                               |
| Adapter           | `src/model/adapter.rs` translates durable events and live chunks into `Transcript::apply` calls; the fixture and every live path share it                                                                                 |
| Live tail         | Chunks write into the streaming assistant message; the committed settlement rewrites that message with the durable content before `step/end`                                                                              |
| Reopen policy     | The worker waits 0.5 s before connecting, so the render thread never blocks; six attempts without progress end in a banner, and selecting the session again retries                        |
| Repaint           | Every follow worker event calls the shell waker, so a resting window still draws streamed text and reopens                                                    |
| Older history     | `hasMore` from the snapshot renders an "Earlier history is not loaded." row                                                                                 |
| Host search       | Enter in the filter submits `session/search`; each request replaces the receiver, so an older result cannot land                                                                                                          |
| Timeline          | Selecting a row opens its transcript in the reused `session-view` timeline; the sidebar lists host matches                                                                                                                |

## Proof

`pwsh -NoProfile -File scripts/check.ps1` runs the build, the tests, formatting, clippy, and the
scene assertions, and prints:

```text
PASS rune-client: build, tests, list, filtered, timeline, live, auth, accessibility
```

`cargo test` covers 33 cases. Slice 2 adds:

```text
test assistant_stream::tests::dense_chunks_stream_in_order ... ok
test assistant_stream::tests::revision_gap_rebaselines ... ok
test assistant_stream::tests::skipped_chunk_index_rebaselines ... ok
test assistant_stream::tests::settlement_waits_for_matching_end ... ok
test assistant_stream::tests::abandoned_attempt_discards_chunks ... ok
test assistant_stream::tests::baseline_replays_the_covered_prefix ... ok
test host::tests::snapshot_and_live_chunk_render_through_the_adapter ... ok
test host::tests::settlement_is_staged_until_its_end_frame ... ok
test host::tests::settlement_replaces_the_streaming_message_in_place ... ok
test host::tests::edited_settlement_renders_without_staging ... ok
test assistant_stream::tests::retried_attempt_restarts_part_ordinals ... ok
test host::tests::rebuilt_snapshot_ignores_the_previous_step_identity ... ok
test host::tests::retried_attempt_restarts_ordinals_and_opens_on_an_empty_delta ... ok
test host::tests::reopen_budget_bounds_a_failing_stream ... ok
test host::tests::selecting_the_dead_session_retries ... ok
test host::tests::abandoned_attempt_reopens_for_a_clean_baseline ... ok
test host::tests::revision_gap_reopens_without_rendering ... ok
test host::tests::durable_gap_reopens ... ok
test host::tests::superseded_search_result_is_dropped ... ok
test transport::tests::follow_stream_parses_snapshot_entries_and_frames ... ok
test result: ok. 33 passed
```

The fake Host rejects a `session/follow` payload that lacks
`payload.args.request.address.sessionId` or `assistantStream: true`, and the follow test asserts the
parsed snapshot cursor, entry, frame, and closing `end`.

## Real host

A `dsh web` host on an OS-assigned port printed its tokenized URL. With that token:

```text
sessions=265
snapshot=True cursor=10441 records=322 hasMore=True messages=44 parts=87 dropped=0
```

The `--follow` diagnostic holds the `$events` generation open while it opens the follow socket,
which proves the two-`/connect` composition: the Host refuses a second socket on one Cookie, so
each stream needs its own exchange. `hasMore=True` confirms the Host's default 50-message window;
the timeline shows "Earlier history is not loaded." Real session ids, paths, and content are not
reproduced here.

`dropped` counts calls the pinned `Transcript` refused, and it is zero on this session: every
translated event landed. Log-only events (`turn/*`, `step/start`, `request/header`, `job/*`,
`workspace/changes`, `goal/change`, `agent/inbox/spliced`, `assistant/attempt` with no message) are
not translated at all; they advance the cursor and never render as blank rows.

## Limits

- Injected `user/message` context is counted, not rendered.
- Live tool-call deltas are folded through the durable settlement, not streamed argument by
  argument; tool cards arrive with the composer slice.
- The real host proved snapshot framing and the durable translation. Live frames and settlement
  staging are proved by the recorded scene and the fake-host tests; a live model call was not
  replayed.
