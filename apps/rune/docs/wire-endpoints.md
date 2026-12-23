# Wire endpoints

Every Host call the client makes, with the mode and the exact `args` object. `args` is keyed by the
business method parameter name (`_request`, `request`), not flattened fields. Source paths are
relative to the repository root; line numbers live in tests, not here.

## Unary calls

| Endpoint         | `args`                                             | Response                                                | Owner                                                                                                          |
| ---------------- | -------------------------------------------------- | ------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------- |
| `session/list`   | `{ "_request": {} }` or `{ "_request": { cursor?: string } }` | `{ items: SessionSummary[] }`                           | [`packages/api/session-controller/src/index.ts`](../../../packages/api/session-controller/src/index.ts) `list` |
| `session/search` | `{ "request": { query: string } }`                 | `{ items: { sessionId, snippet }[], hasMore: boolean }` | same file, `search`                                                                                            |
| `session/create` | `{ "request": { workspaceId?, cwd?, sessionId?, agentPreset? } }` | `{ sessionId, agentPreset? }`                           | same file, `create`                                                                                            |
| `session/prompt` | `{ "request": { requestId, sessionId, mode: "queue" \| "steer", content: PromptContentPart[] } }` | `{ accepted: true }`                                    | same file, `prompt`                                                                                            |
| `session/cancel` | `{ "request": { sessionId } }`                     | `{ accepted: true }`                                    | same file, `cancel`                                                                                            |
| `$events/result` | `{ clientId, eventId, outcome }`                   | `null`                                                  | [`packages/api/gateway/src/index.ts`](../../../packages/api/gateway/src/index.ts) `REMOTE_EVENT_RESULT_ENDPOINT` |

`PromptContentPart` is `{type:'text', text}`, `{type:'file', receiptId}`, or
`{type:'image', mediaType, data, name?}`. `outcome` is `{kind:'next'}`,
`{kind:'result', value?}`, or `{kind:'rejected', error:{name, message, code?, details?}}`.

`$events/result` must use the same Peer (Cookie) as the `$events` socket that received the
`clientId`; the Host rejects a result from another Peer with `gateway/interactions-forbidden`. The
client therefore reuses the live generation's Cookie for every unary call instead of opening a new
`/connect`.

`SessionSummary` fields: `sessionId`, `updatedAt`, `running`, `blank`, `agentAvailable`,
optional `parentSessionId`, `origin`, `cwd`, `projections`
([`packages/api/session-controller/src/types.ts`](../../../packages/api/session-controller/src/types.ts)).

Envelope: `POST /api/<endpoint>` with
`{type:'client-request', rpcId, method, payload:{args}}`; the reply is
`{type:'server-response', rpcId, result:{ok, value|error}}`
([`packages/client/connection/src/rpc.ts`](../../../packages/client/connection/src/rpc.ts)).

## Logical streams over `/api/remote.mux`

| Endpoint         | Open payload                                                                    | Frames                                                       |
| ---------------- | ------------------------------------------------------------------------------- | ------------------------------------------------------------ |
| `$events`        | `{ args: {} }`                                                                  | `ready` (clientId, host.home), `emit`, `waterfall`, `cancel` |
| `session/follow` | `{ "args": { "request": { address, activate, assistantStream, maxMessages?, turnWindow?, beforeSeq? } } }` | `snapshot`, durable event entries, `assistant-stream` frames |

Client frames: `open` `{streamId, endpoint, payload}`, `item` `{streamId, value?}`, `end`,
`cancel`. Host frames: `item` `{streamId, value?}`, `error` `{streamId, error:{code, message,
details}}`, `end` `{streamId}`. The parser mirrors
[`packages/api/gateway/src/stream-protocol.ts`](../../../packages/api/gateway/src/stream-protocol.ts).

### `session/follow` frames

`session/follow` sends one `snapshot`, then durable entries, then live assistant frames
([`packages/api/session-controller/src/types.ts`](../../../packages/api/session-controller/src/types.ts)
`SessionFollowFrame`):

| Value                                                  | Meaning                                                           |
| ------------------------------------------------------ | ----------------------------------------------------------------- |
| `{type:'snapshot', cursor, records, hasMore, assistantStream?}` | Opening window: durable entries, the covered seq, and whether older messages stayed on the Host |
| `{type:'event', event}`                                | One durable Session event with its `seq`                          |
| `{type:'assistant-stream', frame}`                     | Live `start`, `chunk`, or `end` assistant frame                   |

`assistant/attempt` settles an attempt that entered no model history, so it renders as a failed
step and never as a message. `assistant/message` carries the full content plus the compact `stream`.

Each stream opens over its own socket: `/connect` mints a Peer and Cookie per call, and the Host
refuses a second socket on one Cookie with `409`
([`packages/client/connection/README.md`](../../../packages/client/connection/README.md)). The
client therefore runs one `/connect` for `$events` and one per followed Session.

## Journal rules

- The snapshot's `cursor` is the last durable `seq` it covered.
- A durable entry applies only when its `seq` is the next one; duplicates are dropped, and a hole
  reopens the stream for a fresh snapshot instead of guessing.
- Live chunks never move the durable cursor. `end` is the only settlement trigger, and an
  `abandoned` outcome discards the attempt by reopening the stream.

## Assistant-stream fold

| Frame     | Required fields                                                     | Rule                                          |
| --------- | ------------------------------------------------------------------- | --------------------------------------------- |
| `start`   | `attemptId`, `revision`, `startedAfterSeq`, `turn`, `step`          | Opens the attempt; a second open rebaselines  |
| `chunk`   | `attemptId`, `revision`, `index`, `time`, `chunk`                   | `index` must be dense; a skip rebaselines     |
| `end`     | `attemptId`, `revision`, `index`, `outcome`                         | Commits or abandons the attempt               |

`revision` counts the Host's accepted frames for that Session and restarts at `1` for a new Agent
lifecycle. A revision gap rebaselines without rendering. The snapshot baseline
(`{revision, activeAttempt?}`) seeds the attempt and replays `activeAttempt.stream` up to
`nextIndex`, so a reconnect continues the same text instead of duplicating it. `chunk.chunk` is a
raw `StreamChunk` (`text-delta`, `reasoning-delta`, `tool-call-delta`, …); the baseline `stream`
instead holds compact `text-chunks` / `reasoning-chunks` / `tool-call-chunks` / `chunk` records
([`packages/llm/llm/src/assistant-stream.ts`](../../../packages/llm/llm/src/assistant-stream.ts)).

## Forwarded waterfalls

`$events` delivers `{type:'waterfall', event, eventId, agentId, request}` and
`{type:'cancel', eventId}`; the frame carries the Agent, not the Session, so the shell attributes a
pending request to the Session it is showing.

| Event                    | Request                                                                       | Legal reply                                                    |
| ------------------------ | ----------------------------------------------------------------------------- | -------------------------------------------------------------- |
| `approval/request`       | `{ toolName, callId?, reason?, displayReason? }`                              | `'allowed-once' \| 'rejected' \| 'cancelled' \| 'unavailable'` |
| `user-questions/request` | `{ questions: [{ id, question, detail?, header?, options?, multiSelect? }] }` | `{ answers: [{ id, selected: string[], custom?: string }] }`   |

Replies go to `POST /api/$events/result` as
`{args:{clientId, eventId, outcome}}` with `outcome` = `{kind:'next'}`, `{kind:'result', value?}`,
or `{kind:'rejected', error}`. Only owner Peers with `interactions === 'answer'` may answer.

The client answers approvals (`once` → `allowed-once`, `reject` → `rejected`, `always` suppressed)
and questions from the reused dock. Unknown waterfall events are delegated with `{kind:'next'}` so
another answerer in the chain can take them. Escape and the Delegate action send `{kind:'next'}` for
the shown permission; dismissing a question form does the same.

## Known limits

- The follow request omits `maxMessages`, so the Host applies its default window of 50 messages
  ([`packages/api/session-controller/src/history.ts`](../../../packages/api/session-controller/src/history.ts)
  `DEFAULT_MAX_MESSAGES`). `hasMore` renders as an "Earlier history is not loaded" row; paging back
  is not implemented.
- The local filter matches `sessionId`, `cwd`, and the parent id as a lowercased substring. It does
  not fold width or diacritics and does not split the query into terms. Enter submits the same text
  to `session/search`, and a newer query drops the older result.
- TLS (`wss`) is not supported by the socket client yet; the connection halts with a message.
- Durable events with no transcript role are counted, not rendered: `turn/*`, `step/start`,
  `request/header`, `job/*`, `workspace/changes`, `goal/change`, `agent/inbox/spliced`, and
  `assistant/attempt` without an open message.
- Injected `user/message` context (`source.kind` other than `user`) is not rendered yet.
- File attachments sent with a prompt are not drawn on the user bubble; the composer chip shows
  the upload before sending.
- Image uploads (`mediaType` query parameter) and `session/attachment` reads are not wired; the
  attach flow uploads files only.
- A waterfall carries no Session id, so pending requests show on the active Session rather than
  being attributed to their originating Session.

## Exact Fetch routes

| Route                                            | Body                       | Reply                         |
| ------------------------------------------------ | -------------------------- | ----------------------------- |
| `POST /api/session/uploadFileBinary?sessionId=…&name=…` | `application/octet-stream` | HTTP 200 `{ok, value:{receiptId, file}\|error}` |

The upload route answers HTTP 200 even on failure, so the client reads `ok` from the body. A
successful receipt is sent back as `{type:'file', receiptId}` in the next prompt.

## Authentication

`GET /connect?token=…&interactions=answer` returns 302 with `Set-Cookie` and a relative
`Location: ./api/remote.mux`. Redirects stay disabled; cookies are scoped to the authority.
