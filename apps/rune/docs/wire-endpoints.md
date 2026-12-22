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

## Forwarded waterfalls

| Event                    | Request                                                    | Legal reply                                                    |
| ------------------------ | ---------------------------------------------------------- | -------------------------------------------------------------- |
| `approval/request`       | `{ toolName, callId?, reason?, displayReason? }`           | `'allowed-once' \| 'rejected' \| 'cancelled' \| 'unavailable'` |
| `user-questions/request` | `{ questions: [{ id, question, options, multiSelect? }] }` | `{ answers: [{ id, selected: string[], custom?: string }] }`   |

Replies go to `POST /api/$events/result` as
`{args:{clientId, eventId, outcome}}` with `outcome` = `{kind:'next'}`, `{kind:'result', value?}`,
or `{kind:'rejected', error}`. Only owner Peers with `interactions === 'answer'` may answer.

The client opens `$events` to receive a generation and lists sessions; it does not answer
waterfalls yet. While it is the only answering client, an approval request waits until the dock
slice wires the reply path.

## Known limits

- The local filter matches `sessionId`, `cwd`, and the parent id as a lowercased substring. It does
  not fold width or diacritics and does not split the query into terms; host search replaces it
  when the follow stream lands.
- TLS (`wss`) is not supported by the socket client yet; the connection halts with a message.

## Exact Fetch routes

| Route                                            | Body                       | Reply                         |
| ------------------------------------------------ | -------------------------- | ----------------------------- |
| `POST /api/session/uploadFileBinary?sessionId=…` | `application/octet-stream` | HTTP 200 `{ok, value\|error}` |

## Authentication

`GET /connect?token=…&interactions=answer` returns 302 with `Set-Cookie` and a relative
`Location: ./api/remote.mux`. Redirects stay disabled; cookies are scoped to the authority.
