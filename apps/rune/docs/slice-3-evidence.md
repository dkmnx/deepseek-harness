# Slice 3 evidence

Exit criteria: prompt, tool call, approval (answer, delegate, reject), and result through the reused
composer and permission dock; upload through `/api/session/uploadFileBinary`; a failed send keeps
the draft and a duplicate submit is ignored.

## Delivered

| Item             | Where                                                                                                                                                                                            |
| ---------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| Shared cookie    | `src/transport/mod.rs` keeps the live generation's Cookie and `clientId` in `Shared`; prompt, cancel, search, upload, and `$events/result` reuse it                                              |
| Waterfalls       | `$events` forwards `waterfall` and `cancel` items as `Event::Waterfall` and `Event::Cancelled`                                                                                                   |
| Composer         | `ComposerHost` over `src/host.rs`: per-session drafts, attachments, and uploads; `session/prompt` with a per-run request id, text, and file receipts; `session/cancel`; attach via the file dialog; the reused composer view |
| Dock             | `DockHost` over `src/host.rs` and `src/interaction.rs`: approvals map to a permission without save, questions map to form fields, replies go to `$events/result`                                 |
| Dock mapping     | `once` → `allowed-once`, `reject` → `rejected`, `always` suppressed; the question text stays the field prompt even with `header`/`detail`; answers build `{answers:[{id, selected, custom?}]}`; unknown or unrenderable events delegate `next` |
| Delegate         | Escape and the Delegate action (Ctrl/Cmd+Shift+D or the shell button) send `{kind:'next'}`; the shell renders `Request 1 of N` beside the dock                                                   |
| Lifecycle        | `poll` runs `session_view::poll`, `dock::permission::sync`, `dock::question::poll`, and `dock::morph` on a shown-face change; `on_key` routes `dock::question_key` first                         |
| Tool cards       | Durable `tool/call` and `tool/result` map to `session.tool.called` and `session.tool.success/failed`; the `tools` scene asserts the card summary                                                 |
| Upload           | `POST /api/session/uploadFileBinary?sessionId=…&name=…` with `application/octet-stream`; the body's `ok` decides success; the receipt rides the next prompt                                      |

## Proof

`pwsh -NoProfile -File scripts/check.ps1` runs build, tests, formatting, clippy, and the scene
assertions, and prints:

```text
PASS rune-client: build, tests, list, filtered, timeline, live, composer, dock, auth, accessibility
```

`cargo test` covers 62 cases. Slice 3 adds:

```text
test interaction::tests::approval_maps_to_a_permission_without_save ... ok
test interaction::tests::decisions_map_to_dsh_outcomes ... ok
test interaction::tests::questions_map_to_form_fields ... ok
test interaction::tests::answers_keep_every_selected_option ... ok
test interaction::tests::unknown_events_have_no_pending_and_are_delegated ... ok
test transport::tests::prompt_cancel_and_result_share_the_generation_cookie ... ok
test transport::tests::upload_sends_octet_stream_and_parses_the_receipt ... ok
test transport::tests::upload_failure_reports_the_host_error ... ok
test transport::tests::waterfall_and_cancel_frames_reach_the_ui ... ok
test host::tests::prompt_clears_the_draft_only_on_acceptance ... ok
test host::tests::duplicate_submit_is_ignored ... ok
test host::tests::send_requires_a_ready_connection ... ok
test host::tests::waterfall_queue_dedupes_and_cancels ... ok
test host::tests::unknown_waterfalls_are_delegated_not_queued ... ok
test host::tests::permission_reply_needs_a_live_generation ... ok
test host::tests::always_decision_is_suppressed ... ok
test host::tests::question_submit_needs_a_live_generation ... ok
test host::tests::waterfall_replies_reach_the_host ... ok
test host::tests::reject_and_delegate_send_their_outcomes ... ok
test host::tests::cancel_frames_drop_the_dock_entry ... ok
test host::tests::reconnect_clears_pending_interactions ... ok
test host::tests::send_uses_a_unique_request_id ... ok
test host::tests::cancelled_upload_does_not_attach ... ok
test host::tests::concurrent_uploads_all_attach ... ok
test interaction::tests::header_and_detail_keep_the_question_text_as_the_prompt ... ok
test interaction::tests::a_question_without_an_id_is_not_renderable ... ok
test ui_tests::clicking_send_submits_once_and_keeps_the_draft_until_accepted ... ok
test host::tests::sending_keeps_other_sessions_composer_state ... ok
test ui_tests::typing_a_custom_answer_lands_in_the_reply_batch ... ok
test result: ok. 62 passed
```

The fake Host answers `/connect`, list, search, prompt, cancel, `$events/result`, and upload. The
tests assert the exact prompt, cancel, and result args, the `application/octet-stream` upload
headers, and that prompt, cancel, search, and result reuse the generation Cookie (one `/connect`).
`waterfall_replies_reach_the_host` drives `waterfall` frames through `apply` → the dock reply path →
`$events/result` and asserts `allowed-once`, the question batch, and the delegated `next`; the
`cancel_frames_drop_the_dock_entry` and reconnect tests cover queue removal.

## Real host

A `dsh web` host started with `DSH_HOME` pointing at a temporary directory:

```text
host=http://127.0.0.1:55764 tokenLength=43
created session length=44
send={"accepted":true,"receipt":"<uuid>"}
follow snapshot=True cursor=18 records=19 messages=1 parts=1 dropped=0
types=permission/preset,sandbox/mode,approval/policy,agent/inbox/spliced,turn/start,agent/inbox/spliced,step/start,system/message,user/message,user/message,user/message,user/message,request/header,request/context,session/title,session/title-llm-request,assistant/attempt,step/end,turn/end
```

`--create` minted a Session, `--send` uploaded a file and submitted text plus the file receipt, and
the follow snapshot contains the prompt's `user/message`. The turn ended as `assistant/attempt`
because the temporary home has no model credentials. Real session ids and receipts are not
reproduced here.

## Limits

- A waterfall frame carries the Agent, not the Session, so pending requests show on the active
  Session.
- File attachments are not drawn on the sent user bubble; the composer chip shows them before
  sending.
- Image uploads (`mediaType`) and `session/attachment` reads are not wired.
- The real host proved create, upload, prompt acceptance, and follow. The approval, question,
  delegate, and cancel round trips are proved by the fake Host end to end, not by a live tool call.
- Upload progress is not measured; the chip shows `0` percent until the receipt arrives.
