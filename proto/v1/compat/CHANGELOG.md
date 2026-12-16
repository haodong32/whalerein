# Protocol compatibility baseline changes

## Compatible additions (WebSocket quota reason)

Rationale: a workspace quota block on the `receipt`, `state` and `heartbeat-ack`
lanes answers `503` and must be distinguishable from a retryable outage without
borrowing `403`, which only means lost authority. Old peers ignore both new
fields and keep treating `503` as retryable.

- added enum value `ErrorCode.quota_exhausted` (29), action `retry`
- added field `WsFrame.reason` (tag 9, `ErrorCode`), zero means none
- added field `WsFrame.retry_after_ms` (tag 10, `uint32`), zero means unknown

## Compatible additions (attachment object profile v4)

Rationale: the attachment object has one documented wire profile. STREAM frames
are exactly 1 MiB of plaintext except for the final frame, the 7-byte nonce and
AAD are pinned, and `AttachmentMetadata.object` is required. No enum value,
tag or field type changes, and the compatibility baseline has no attachment
profile version field, so profile v4 is recorded in `WIRE.md` and in the shared
vector rather than as a numeric bump.

- documented the STREAM BE32 frame profile, nonce layout and
  `whalerein/attachment/v4|{nonce_hex}|{plaintext_bytes}` AAD in `WIRE.md`
- documented that `AttachmentMetadata.object` is required and transfer-only
  metadata is retired; `size == 0` means unknown and `plaintext_bytes` is the
  effective total
- added `proto/v1/testdata/attachment_stream_v4.json`, an independently
  generated golden vector shared by Host and Core tests
- kept the legacy 12-byte one-shot profile decodable, but only through an
  `AttachmentObject`

## Compatible additions (relay epoch 6)

Rationale: One deployment-fixed object backend for references. Relay epoch 6
adds direct S3 multipart grants and download plans while keeping one reference
and one authorized object-read entry point. Application protocol version stays
1; epoch-5 envelopes and object requests are rejected.

- added enum value `RelayEpoch.RELAY_EPOCH_V6` (6)
- added field `RelayObjectReserveRequest.part_intents` (tag 16)
- added field `RelayObjectReservation.upload_parts` (tag 7), `.upload_id` (tag 8), `.part_expires_at_unix_ms` (tag 9)
- added field `RelayObjectFinishRequest.completed_parts` (tag 6)
- added messages `RelayObjectPartIntent`, `RelayObjectPartGrant`, `RelayObjectHeader`, `RelayObjectPartResult`, `RelayObjectDownloadPlan`

## Breaking change accepted

Rationale: Hard cut within application protocol v1 (OpenSpec complete-conversation-content D-05): replace the text-only notice/tool/live and flattened send-reply shapes with the single revised contract. No old-contract reader or compatibility bridge is shipped, so the prior baseline cannot describe a supported peer. Pairing, grants, source sessions, cursors and command recovery identities are retained; projection-versioned history is rebuilt by Core, and installed iOS builds on the prior contract are fenced.

- removed field ContentBlock.tool_call (tag 3) and reserved tag 3; the retired name stays reserved
- removed field ContentBlock.tool_result (tag 4) and reserved tag 4; the retired name stays reserved
- added `ContentBlock.tool_activity` (`ToolActivity`) at fresh tag 8 so an old peer decodes an unknown field instead of silently decoding the retired message type
- changed type_name of LiveFrame.delta: 'whalerein.v1.TextContent' -> 'whalerein.v1.LiveBlockDelta'
- changed type_name of LiveFrame.reset: 'whalerein.v1.TextContent' -> 'whalerein.v1.LiveBlockReset'
- tag 2 of MessageReply was reused from message_id to submitted_message_id
- changed json_name of MessageReply.message_id: 'messageId' -> 'submittedMessageId'
- removed field MessageReply.attempt_id (tag 4)
- removed field MessageReply.text (tag 5)
- changed type of NoticeContent.category: 'TYPE_STRING' -> 'TYPE_ENUM'
- changed type_name of NoticeContent.category: None -> 'whalerein.v1.NoticeCategory'
- tag 2 of NoticeContent was reused from text to state
- changed type of NoticeContent.text: 'TYPE_STRING' -> 'TYPE_ENUM'
- changed type_name of NoticeContent.text: None -> 'whalerein.v1.NoticeState'
- changed json_name of NoticeContent.text: 'text' -> 'state'
- tag 2 of ReadMessageReply was reused from message_id to submitted_message_id
- changed json_name of ReadMessageReply.message_id: 'messageId' -> 'submittedMessageId'
- removed message ToolCallContent
- removed message ToolResultContent

Compatible additions in the same reviewed change:

- added field `RequestTransportMetadata.revocation_generation` (tag 3); `grant_generation` and `revocation_generation` are both captured at submission and both must match for ciphertext release
## Breaking change accepted

Rationale: Coordinated relay epoch 3 hard cut: inline-or-reference transport replaces TransportFrame, fragment budgets and per-direction transport flags; application protocol version stays 1.

- removed field HostReady.transport_version (tag 4)
- removed field HostRequest.client_transport_version (tag 12)
- removed field HostRequest.relay_transport_version (tag 13)
- removed field TransportBudget.fragment_payload_bytes (tag 2)
- removed field TransportBudget.fragment_count (tag 3)
- removed field TransportBudget.fragment_idle_timeout_ms (tag 7)
- removed message TransportFrame

## Breaking change accepted

Rationale: Hard cut to relay epoch 4: the live delivery class is QoS 0 on dedicated live topics; epoch 3 is rejected.

- removed enum value RelayEpoch.RELAY_EPOCH_V3 (3)
## Breaking change accepted

Rationale: A watch lease renewal answers with transition markers instead of the full session state. The periodic control message could grow without bound with the transcript and be rejected by the transport budget for reasons unrelated to connectivity, which Core then treated as a reconnect forever. Leases now carry watch_id, lease_ms and the revision/run-phase/epoch/history-head/projection markers, and content stays on the event stream and the paged history read; all peers ship together as one artifact set.

- changed type_name of WatchStates.watches: 'whalerein.v1.WatchReady' -> 'whalerein.v1.WatchLease'

## Breaking change accepted

Rationale: Pending approvals left SessionState. Session state is a bounded transition summary (session, epoch, revision, history head, run phase, projection, question descriptor); approvals are content and travel only through the bounded ApprovalList query and are merged by Core into the state it emits. A state that carries approvals grows with the pending set and can exceed the transport budget for reasons unrelated to connectivity.

- removed field SessionState.approvals (tag 6)

## Breaking change accepted

Rationale: Coordinated relay epoch 5 hard cut: MQTT 5 query request/reply replaces the post-pairing HTTPS handshake and durable query/poll path, queries carry Broker connection and enrollment scope, and RefreshWatches is replaced by a read-only version check. Application protocol stays version 1 and durable credentials, grants, source history and command recovery identities are retained.

- removed message RefreshWatches
- tag 13 of RequestPayload was reused from refresh_watches to check_versions
- changed type_name of RequestPayload.refresh_watches: 'whalerein.v1.RefreshWatches' -> 'whalerein.v1.CheckVersions'
- changed json_name of RequestPayload.refresh_watches: 'refreshWatches' -> 'checkVersions'
- tag 13 of ResponsePayload was reused from watch_states to version_checks
- changed type_name of ResponsePayload.watch_states: 'whalerein.v1.WatchStates' -> 'whalerein.v1.VersionChecks'
- changed json_name of ResponsePayload.watch_states: 'watchStates' -> 'versionChecks'
- removed message WatchLease
- removed message WatchStates
- removed enum value RelayEpoch.RELAY_EPOCH_V4 (4)

## Breaking change accepted

Rationale: protocol v1 removes obsolete attachment Pull/Close messages; AttachmentOpen now returns one encrypted relay object

- removed message AttachmentPart
- removed message CloseAttachment
- removed message CloseAttachmentResult
- removed message PullAttachment
- removed field RequestPayload.pull_attachment (tag 321)
- removed field RequestPayload.close_attachment (tag 322)
- removed field ResponsePayload.attachment_part (tag 321)
- removed field ResponsePayload.close_attachment_result (tag 322)

## Breaking change accepted

Rationale: Application protocol version 2 replaces source catalog instance identifiers with stable Agent identities and requires explicit Agent routing. The same upgrade adds signed Host presence summaries and standalone pairing approval and revocation fields.

- tag 5 of CreateSession was reused from instance_id to agent_id
- changed json_name of CreateSession.instance_id: 'instanceId' -> 'agentId'
- tag 1 of ListModels was reused from instance_id to agent_id
- changed json_name of ListModels.instance_id: 'instanceId' -> 'agentId'
- tag 1 of SourceInstance was reused from instance_id to agent_id
- changed json_name of SourceInstance.instance_id: 'instanceId' -> 'agentId'
- tag 3 of SourceInstance was reused from label to name
- changed json_name of SourceInstance.label: 'label' -> 'name'

## Breaking change accepted

Rationale: Hard cut to whalerein/v1 post-quantum SIGMA-I hybrid cryptography

- removed field HostReady.authorization_public_key (tag 3)
- removed field HostReady.route_signing_public_key (tag 13)
- removed field HostReady.route_noise_public_key (tag 14)

## Breaking change accepted

Rationale: Bind managed route attachment and enrollment to the hybrid v1 Host keys

- removed field HostEnrollmentRequest.host_noise_public_key (tag 5)
- removed field HostEnrollmentStatus.host_noise_public_key (tag 7)
- removed field HostRouteAttach.host_noise_public_key (tag 12)

## Breaking change accepted

Rationale: hard cut from MQTT to WebSocket: rename mqtt_url to ws_url and mqtt_connections_active to ws_connections_active with unchanged field numbers

- tag 2 of HostCredential was reused from mqtt_url to ws_url
- changed json_name of HostCredential.mqtt_url: 'mqttUrl' -> 'wsUrl'
- tag 5 of NodeIdentity was reused from mqtt_url to ws_url
- changed json_name of NodeIdentity.mqtt_url: 'mqttUrl' -> 'wsUrl'
- tag 10 of NodeReport was reused from mqtt_connections_active to ws_connections_active
- changed json_name of NodeReport.mqtt_connections_active: 'mqttConnectionsActive' -> 'wsConnectionsActive'
- tag 4 of RouteDiscovery was reused from mqtt_url to ws_url
- changed json_name of RouteDiscovery.mqtt_url: 'mqttUrl' -> 'wsUrl'

## Breaking change accepted

Rationale: hard cut to the client-delivered scoped authority v2

- removed message AuthorityRenewalRequest
- removed message AuthorityRenewalResponse
- removed field ScopedAuthority.grant_generation (tag 10)
- removed field ScopedAuthority.host_grant_generation (tag 11)
- removed field ScopedAuthority.serving_node_id (tag 12)
- removed field ScopedAuthority.route_generation (tag 13)

## Breaking change accepted

Rationale: remove the retired authority acknowledgement surface

- removed message AuthorityAcknowledgement

## Breaking change accepted

Rationale: Remove retired nodesync.proto and rename legacy noise_message to handshake_message before environment reset

- tag 4 of PairingClaim was reused from noise_message to handshake_message
- changed json_name of PairingClaim.noise_message: 'noiseMessage' -> 'handshakeMessage'
- tag 4 of PairingClaimRequest was reused from noise_message to handshake_message
- changed json_name of PairingClaimRequest.noise_message: 'noiseMessage' -> 'handshakeMessage'
- tag 4 of PairingClaimResponse was reused from noise_message to handshake_message
- changed json_name of PairingClaimResponse.noise_message: 'noiseMessage' -> 'handshakeMessage'
- tag 1 of PairingClaimResult was reused from noise_message to handshake_message
- changed json_name of PairingClaimResult.noise_message: 'noiseMessage' -> 'handshakeMessage'

