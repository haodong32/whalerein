package sync

import (
	"context"
	"errors"
	"fmt"
	"strings"
	stdsync "sync"
	"time"

	"google.golang.org/protobuf/proto"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/store"
)

var errSnapshotApplyStalled = errors.New("sync: snapshot apply stalled")

// Run starts the poll loop and the push worker and blocks until the context is
// canceled. Cancellation aborts any in-flight long-poll, so shutdown never
// waits for a full hold.
func (c *Client) Run(ctx context.Context) error {
	if c == nil {
		return nil
	}
	runCtx, cancel := context.WithCancel(ctx)
	defer cancel()
	if err := c.store.RecoverNodeSyncOutbox(runCtx); err != nil {
		c.logger.Warn("node sync outbox recovery failed", "error", err.Error())
	}
	var waitGroup stdsync.WaitGroup
	waitGroup.Add(3)
	go func() {
		defer waitGroup.Done()
		c.pollLoop(runCtx)
	}()
	go func() {
		defer waitGroup.Done()
		c.pushLoop(runCtx)
	}()
	go func() {
		defer waitGroup.Done()
		c.pruneLoop(runCtx)
	}()
	waitGroup.Wait()
	return nil
}

// nodeSyncPruneInterval is how often acknowledged transport rows are pruned.
const nodeSyncPruneInterval = 24 * time.Hour

func (c *Client) pruneLoop(ctx context.Context) {
	c.pruneNodeSync(ctx)
	ticker := time.NewTicker(nodeSyncPruneInterval)
	defer ticker.Stop()
	for {
		select {
		case <-ctx.Done():
			return
		case <-ticker.C:
			c.pruneNodeSync(ctx)
		}
	}
}

func (c *Client) pruneNodeSync(ctx context.Context) {
	removed, err := c.store.PruneNodeSync(ctx, c.clock(), store.NodeSyncRetention)
	if err != nil {
		if ctx.Err() == nil {
			c.logger.Warn("node sync retention prune failed", "error", err.Error())
		}
		return
	}
	if removed > 0 {
		c.logger.Info("node sync retention pruned", "rows", removed)
	}
}

func (c *Client) pollLoop(ctx context.Context) {
	for ctx.Err() == nil {
		c.holdMu.Lock()
		delay := c.nextSyncAfter
		c.nextSyncAfter = 0
		c.holdMu.Unlock()
		if delay > 0 && !sleepCtx(ctx, delay) {
			return
		}
		now := c.clock()
		if err := c.store.ExpireNodeSyncRequests(ctx, now); err != nil {
			c.logger.Warn("node sync request expiry failed", "error", err.Error())
		}
		events, err := c.store.ClaimNodeSyncOutbox(ctx, now, retryInterval, false, maxBatch)
		if err != nil {
			c.logger.Warn("node sync outbox claim failed", "error", err.Error())
			if !sleepCtx(ctx, c.backoffDelay()) {
				return
			}
			continue
		}
		acks, err := c.store.NodeSyncPendingAcks(ctx, maxBatch)
		if err != nil {
			c.logger.Warn("node sync ack read failed", "error", err.Error())
		}
		request, err := c.buildRequest(ctx, false, acks, events, nil)
		if err != nil {
			c.releaseOutbox(events)
			c.logger.Warn("node sync request build failed", "error", err.Error())
			if !sleepCtx(ctx, c.backoffDelay()) {
				return
			}
			continue
		}
		response, err := c.post(ctx, request, c.pollTimeout())
		if err != nil {
			c.releaseOutbox(events)
			c.restoreQueryResults(request.GetQueryResults())
			if ctx.Err() != nil {
				return
			}
			c.noteFailure(err)
			c.logger.Warn("node sync poll failed", "error", err.Error())
			if !sleepCtx(ctx, c.backoffDelay()) {
				return
			}
			continue
		}
		if err := c.store.MarkNodeSyncAcksSent(ctx, inboxIDs(acks)); err != nil {
			c.logger.Warn("node sync ack update failed", "error", err.Error())
		}
		if err := c.store.MarkNodeSyncOutboxDelivered(ctx, outboxIDs(events), c.clock()); err != nil {
			c.logger.Warn("node sync outbox update failed", "error", err.Error())
		}
		if c.handleResponse(ctx, response, false) {
			c.noteFailure(errSnapshotApplyStalled)
			if !sleepCtx(ctx, c.backoffDelay()) {
				return
			}
			continue
		}
		c.noteSuccess()
	}
}

func (c *Client) pushLoop(ctx context.Context) {
	timer := time.NewTimer(time.Hour)
	if !timer.Stop() {
		<-timer.C
	}
	defer timer.Stop()
	for ctx.Err() == nil {
		select {
		case <-ctx.Done():
			return
		case <-c.wake:
		case <-timer.C:
		}
		now := c.clock()
		if err := c.store.ExpireNodeSyncRequests(ctx, now); err != nil {
			c.logger.Warn("node sync request expiry failed", "error", err.Error())
		}
		claimed := false
		for ctx.Err() == nil {
			items, err := c.store.ClaimNodeSyncOutbox(ctx, c.clock(), retryInterval, true, maxBatch)
			if err != nil {
				c.logger.Warn("node sync outbox claim failed", "error", err.Error())
				break
			}
			if len(items) == 0 {
				break
			}
			claimed = true
			remaining := items
			pushFailed := false
			for len(remaining) > 0 && ctx.Err() == nil {
				events, requests, overflow := partitionOutbox(remaining, maxRequestsPerEnvelope)
				sent := make([]store.NodeSyncOutboxItem, 0, len(events)+len(requests))
				sent = append(sent, events...)
				sent = append(sent, requests...)
				request, err := c.buildRequest(ctx, true, nil, events, requests)
				if err != nil {
					c.releaseOutbox(remaining)
					c.logger.Warn("node sync push build failed", "error", err.Error())
					pushFailed = true
					break
				}
				response, err := c.post(ctx, request, c.config.PushTimeout)
				if err != nil {
					c.releaseOutbox(remaining)
					c.restoreQueryResults(request.GetQueryResults())
					if ctx.Err() != nil {
						return
					}
					c.logger.Warn("node sync push failed", "error", err.Error())
					pushFailed = true
					break
				}
				if err := c.store.MarkNodeSyncOutboxDelivered(ctx, outboxIDs(sent), c.clock()); err != nil {
					c.logger.Warn("node sync outbox update failed", "error", err.Error())
				}
				c.handleResponse(ctx, response, true)
				remaining = overflow
			}
			if len(remaining) > 0 && !pushFailed {
				c.releaseOutbox(remaining)
				break
			}
			if pushFailed || len(items) < maxBatch {
				break
			}
		}
		if claimed {
			timer.Reset(retryInterval)
		}
	}
}

func (c *Client) buildRequest(ctx context.Context, push bool, acks []store.NodeSyncInboxItem,
	events, requests []store.NodeSyncOutboxItem) (*whalereinv1.NodeSyncRequest, error) {
	request := &whalereinv1.NodeSyncRequest{
		NodeId: c.config.NodeID, Incarnation: c.config.Incarnation,
		Health: c.health(ctx), Push: push,
	}
	for _, item := range acks {
		ack := &whalereinv1.NodeSyncAck{ItemId: item.ItemID, Status: ackStatus(item.State), Error: item.Error}
		if len(item.Receipt) > 0 {
			receipt := &whalereinv1.NodeSyncPayload{}
			if err := protojsonUnmarshal(item.Receipt, receipt); err == nil {
				ack.Receipt = receipt
			}
		}
		request.Acks = append(request.Acks, ack)
	}
	for _, item := range events {
		payload := &whalereinv1.NodeSyncPayload{}
		if err := protojsonUnmarshal(item.Payload, payload); err != nil {
			return nil, fmt.Errorf("sync: decode event payload: %w", err)
		}
		request.Events = append(request.Events, &whalereinv1.NodeSyncEvent{
			EventId: item.EventID, Kind: item.Kind, Payload: payload,
		})
	}
	for _, item := range requests {
		payload := &whalereinv1.NodeSyncPayload{}
		if err := protojsonUnmarshal(item.Payload, payload); err != nil {
			return nil, fmt.Errorf("sync: decode request payload: %w", err)
		}
		request.Requests = append(request.Requests, &whalereinv1.NodeSyncRequestItem{
			RequestId: item.EventID, Kind: item.Kind, Payload: payload,
			DeadlineUnixMs: item.Deadline.UnixMilli(),
		})
	}
	// Hello is idempotent for the process lifetime and can be the first
	// request after start; include it on push requests too so a request
	// cannot be refused as an unregistered incarnation before the first poll.
	request.Hello = c.nextHello()
	if !push {
		applied, err := c.store.NodeSyncAppliedEntries(ctx)
		if err != nil {
			return nil, err
		}
		for _, entry := range appliedWindow(applied, c.appliedOffset.Load(), maxReportedApplied) {
			request.Applied = append(request.Applied, &whalereinv1.NodeSyncApplied{
				Kind: entry.Kind, ResourceId: entry.ResourceID, Revision: entry.Revision,
			})
		}
		if len(applied) > maxReportedApplied {
			c.appliedOffset.Store(c.appliedOffset.Load() + uint64(maxReportedApplied))
		}
		digests, err := c.store.NodeSyncDigests(ctx)
		if err != nil {
			return nil, err
		}
		request.Digests = digests
		switch {
		case len(events) > 0 || len(acks) > 0:
			request.WaitMs = proto.Uint32(0)
		default:
			request.WaitMs = proto.Uint32(uint32(c.Hold().Milliseconds()))
		}
	}
	// Query results are ephemeral: they are drained here so the next request,
	// poll or push, answers every query exactly once. A failed request restores
	// them for the retry.
	request.QueryResults = c.takeQueryResults()
	return request, nil
}

func (c *Client) handleResponse(ctx context.Context, response *whalereinv1.NodeSyncResponse, push bool) bool {
	if response == nil {
		return false
	}
	if !push {
		c.handleCommands(ctx, response.Commands)
	}
	// Queries are ephemeral reads. They are applied here and answered in the
	// next request; pushing or polling later cannot change the outcome.
	c.handleQueries(ctx, response.GetQueries())
	snapshotApplied, snapshotFailed := 0, 0
	for _, snapshot := range response.Snapshots {
		applied, failed := c.handleSnapshot(ctx, snapshot)
		snapshotApplied += applied
		snapshotFailed += failed
	}
	if len(response.EventResults) > 0 {
		ids := make([]string, 0, len(response.EventResults))
		for _, result := range response.EventResults {
			if result.GetEventId() != "" {
				ids = append(ids, result.GetEventId())
			}
		}
		if err := c.store.AckNodeSyncOutbox(ctx, ids); err != nil {
			c.logger.Warn("node sync event ack failed", "error", err.Error())
		}
	}
	for _, item := range response.Responses {
		c.completeRequest(item.GetRequestId(), item.GetPayload(), item.GetError())
	}
	c.applyHints(response.Hints)
	return snapshotFailed > 0 && snapshotApplied == 0
}

func (c *Client) handleCommands(ctx context.Context, commands []*whalereinv1.NodeSyncCommand) {
	for _, command := range commands {
		if command.GetItemId() == "" {
			continue
		}
		if err := c.acceptCommand(ctx, command); err != nil {
			c.logger.Warn("node sync command failed", "kind", command.GetKind(), "error", err.Error())
		}
	}
}

// appliedExpiry returns the resource deadline recorded with the applied
// revision. Only ephemeral session permits carry one; persistent block state
// uses the zero time and is never pruned by expiry.
func appliedExpiry(kind string, payload *whalereinv1.NodeSyncPayload) time.Time {
	if kind != "session_permit" {
		return time.Time{}
	}
	permit := payload.GetSessionPermit()
	if permit == nil {
		return time.Time{}
	}
	ms := permit.GetAuthorization().GetExpiresAtUnixMs()
	if ms <= 0 {
		return time.Time{}
	}
	return time.UnixMilli(ms).UTC()
}

func (c *Client) acceptCommand(ctx context.Context, command *whalereinv1.NodeSyncCommand) error {
	raw, err := commandPayload(command.GetPayload())
	if err != nil {
		return err
	}
	item := store.NodeSyncInboxItem{
		ItemID: command.GetItemId(), Kind: command.GetKind(),
		ResourceID: command.GetResourceId(), Revision: command.GetRevision(),
		Payload: raw, ReceivedAt: c.clock(),
	}
	if err := c.store.SaveNodeSyncCommand(ctx, item); err != nil {
		return err
	}
	applied, ok, err := c.store.NodeSyncAppliedRevision(ctx, item.Kind, item.ResourceID)
	if err != nil {
		return err
	}
	if ok && item.Revision <= applied {
		return c.store.FinishNodeSyncCommand(ctx, item.ItemID, item.Kind, item.ResourceID,
			item.Revision, store.NodeSyncCommandStale, nil, "", appliedExpiry(item.Kind, command.GetPayload()))
	}
	handler, ok := c.handlerFor(item.Kind)
	if !ok {
		return c.store.FinishNodeSyncCommand(ctx, item.ItemID, item.Kind, item.ResourceID,
			item.Revision, store.NodeSyncCommandRefused, nil, ErrUnknownCommandKind.Error(), appliedExpiry(item.Kind, command.GetPayload()))
	}
	receipt, err := handler.Apply(ctx, Command{
		ItemID: item.ItemID, Kind: item.Kind, ResourceID: item.ResourceID,
		Revision: item.Revision, Payload: command.GetPayload(),
	})
	if err != nil {
		return c.store.FinishNodeSyncCommand(ctx, item.ItemID, item.Kind, item.ResourceID,
			item.Revision, store.NodeSyncCommandFailed, nil, boundedError(err), appliedExpiry(item.Kind, command.GetPayload()))
	}
	receiptRaw, err := commandPayload(receipt.Payload)
	if err != nil {
		receiptRaw = nil
	}
	return c.store.FinishNodeSyncCommand(ctx, item.ItemID, item.Kind, item.ResourceID,
		item.Revision, store.NodeSyncCommandApplied, receiptRaw, "", appliedExpiry(item.Kind, command.GetPayload()))
}

// handleQueries applies every query in one response and queues its answer.
// A query without an id cannot be answered; an unknown kind and a handler
// error are both reported as an error result so Cloud never waits silently.
func (c *Client) handleQueries(ctx context.Context, queries []*whalereinv1.NodeSyncQuery) {
	for _, query := range queries {
		if query.GetQueryId() == "" {
			continue
		}
		result := &whalereinv1.NodeSyncQueryResult{QueryId: query.GetQueryId()}
		handler, ok := c.queryHandlerFor(query.GetKind())
		if !ok {
			result.Error = boundedError(ErrUnknownQueryKind)
			c.queueQueryResult(result)
			continue
		}
		receipt, err := handler.Apply(ctx, Command{
			Kind: query.GetKind(), Payload: query.GetPayload(),
		})
		if err != nil {
			result.Error = boundedError(err)
		} else {
			result.Payload = receipt.Payload
		}
		c.queueQueryResult(result)
	}
}

func (c *Client) queueQueryResult(result *whalereinv1.NodeSyncQueryResult) {
	if result == nil {
		return
	}
	c.queryResultsMu.Lock()
	c.queryResults = append(c.queryResults, result)
	c.queryResultsMu.Unlock()
}

func (c *Client) takeQueryResults() []*whalereinv1.NodeSyncQueryResult {
	c.queryResultsMu.Lock()
	defer c.queryResultsMu.Unlock()
	results := c.queryResults
	c.queryResults = nil
	return results
}

func (c *Client) restoreQueryResults(results []*whalereinv1.NodeSyncQueryResult) {
	if len(results) == 0 {
		return
	}
	c.queryResultsMu.Lock()
	c.queryResults = append(results, c.queryResults...)
	c.queryResultsMu.Unlock()
}

func (c *Client) hasQueryResults() bool {
	c.queryResultsMu.Lock()
	defer c.queryResultsMu.Unlock()
	return len(c.queryResults) > 0
}

func (c *Client) handleSnapshot(ctx context.Context, snapshot *whalereinv1.NodeSyncSnapshot) (int, int) {
	if snapshot.GetKind() == "" {
		return 0, 0
	}
	handler, registered := c.handlerFor(snapshot.GetKind())
	appliedCount, failedCount := 0, 0
	for _, item := range snapshot.GetItems() {
		if item.GetResourceId() == "" {
			continue
		}
		applied, ok, err := c.store.NodeSyncAppliedRevision(ctx, snapshot.GetKind(), item.GetResourceId())
		if err != nil {
			c.logger.Warn("node sync snapshot read failed", "kind", snapshot.GetKind(), "error", err.Error())
			failedCount++
			continue
		}
		if ok && item.GetRevision() <= applied {
			continue
		}
		if !registered {
			c.logger.Warn("node sync snapshot kind has no handler", "kind", snapshot.GetKind())
			failedCount++
			continue
		}
		if _, err := handler.Apply(ctx, Command{
			Kind: snapshot.GetKind(), ResourceID: item.GetResourceId(),
			Revision: item.GetRevision(), Payload: item.GetPayload(),
		}); err != nil {
			c.logger.Warn("node sync snapshot apply failed", "kind", snapshot.GetKind(), "error", err.Error())
			failedCount++
			continue
		}
		if _, err := c.store.AdvanceNodeSyncApplied(ctx, snapshot.GetKind(), item.GetResourceId(), item.GetRevision(), appliedExpiry(snapshot.GetKind(), item.GetPayload())); err != nil {
			c.logger.Warn("node sync snapshot persist failed", "kind", snapshot.GetKind(), "error", err.Error())
			failedCount++
			continue
		}
		appliedCount++
	}
	return appliedCount, failedCount
}

func (c *Client) applyHints(hints *whalereinv1.NodeSyncHints) {
	if hints == nil {
		return
	}
	c.holdMu.Lock()
	defer c.holdMu.Unlock()
	if hints.GetHoldMs() > 0 {
		hint := time.Duration(hints.GetHoldMs()) * time.Millisecond
		if hint > c.config.Hold {
			hint = c.config.Hold
		}
		c.hintHold = hint
		if c.hold > hint {
			c.hold = hint
		}
	}
	if hints.GetReportIntervalMs() > 0 {
		interval := time.Duration(hints.GetReportIntervalMs()) * time.Millisecond
		if interval < time.Second {
			interval = time.Second
		}
		if interval > time.Hour {
			interval = time.Hour
		}
		c.reportInterval = interval
	}
	if hints.GetNextSyncAfterMs() >= 0 {
		delay := time.Duration(hints.GetNextSyncAfterMs()) * time.Millisecond
		if delay > MaxHold {
			delay = MaxHold
		}
		// A pending query answer must leave with the next request, so it
		// overrides a Cloud hint to wait before polling again.
		if c.hasQueryResults() {
			delay = 0
		}
		c.nextSyncAfter = delay
	}
	c.placement = hints.GetPlacementEligible()
}

func (c *Client) noteFailure(err error) {
	c.holdMu.Lock()
	defer c.holdMu.Unlock()
	if holdPressure(err) {
		c.failures++
		if c.failures >= holdDecayThreshold {
			c.halveHoldLocked()
			c.failures = 0
		}
		c.backoff = holdPressureBackoff
		return
	}
	c.failures = 0
	if c.backoff <= 0 {
		c.backoff = initialBackoff
		return
	}
	c.backoff *= 2
	if c.backoff > maxBackoff {
		c.backoff = maxBackoff
	}
}

func (c *Client) noteSuccess() {
	c.holdMu.Lock()
	defer c.holdMu.Unlock()
	c.failures = 0
	c.backoff = 0
	max := c.effectiveMaxHoldLocked()
	if c.hold < MinHold {
		c.hold = MinHold
	}
	if c.hold > max {
		c.hold = max
	}
	if c.hold < max {
		step := c.hold / 10
		if step < 250*time.Millisecond {
			step = 250 * time.Millisecond
		}
		c.hold += step
		if c.hold > max {
			c.hold = max
		}
	}
}

func (c *Client) halveHoldLocked() {
	max := c.effectiveMaxHoldLocked()
	c.hold /= 2
	if c.hold > max {
		c.hold = max
	}
	if c.hold < MinHold && max >= MinHold {
		c.hold = MinHold
	}
}

func (c *Client) effectiveMaxHoldLocked() time.Duration {
	max := c.config.Hold
	if c.hintHold > 0 && c.hintHold < max {
		max = c.hintHold
	}
	return max
}

func (c *Client) backoffDelay() time.Duration {
	c.holdMu.Lock()
	defer c.holdMu.Unlock()
	if c.backoff <= 0 {
		return initialBackoff
	}
	return c.backoff
}

func (c *Client) pollTimeout() time.Duration {
	return c.Hold() + c.config.RequestTimeout
}

func (c *Client) releaseOutbox(items []store.NodeSyncOutboxItem) {
	if len(items) == 0 {
		return
	}
	if err := c.store.ReleaseNodeSyncOutbox(context.Background(), outboxIDs(items), c.clock(), "request failed"); err != nil {
		c.logger.Warn("node sync outbox release failed", "error", err.Error())
	}
}

func commandPayload(payload *whalereinv1.NodeSyncPayload) ([]byte, error) {
	if payload == nil {
		return []byte("{}"), nil
	}
	raw, err := protojsonMarshal(payload)
	if err != nil {
		return nil, fmt.Errorf("sync: encode payload: %w", err)
	}
	return raw, nil
}

// appliedWindow returns a bounded rotating window of the durable applied map.
// The account service caps one envelope at 1024 entries; a node whose map grew
// larger must report it across several polls. Cloud merges each delivery, so
// the node's full digest becomes comparable once every entry has been sent.
func appliedWindow(entries []store.NodeSyncApplied, offset uint64, limit int) []store.NodeSyncApplied {
	if limit <= 0 || len(entries) <= limit {
		return entries
	}
	start := int(offset % uint64(len(entries)))
	window := make([]store.NodeSyncApplied, 0, limit)
	for index := 0; index < limit; index++ {
		window = append(window, entries[(start+index)%len(entries)])
	}
	return window
}

func ackStatus(state string) string {
	switch state {
	case store.NodeSyncCommandRefused:
		return "refused"
	case store.NodeSyncCommandFailed:
		return "failed"
	default:
		// Applied and stale both mean the durable state already covers the
		// command; the contract has no separate stale acknowledgement.
		return "applied"
	}
}

func boundedError(err error) string {
	if err == nil {
		return ""
	}
	message := err.Error()
	if len(message) > 256 {
		// A byte slice can split a multi-byte rune. The result is persisted and
		// re-sent as a protojson string, whose encoder rejects invalid UTF-8,
		// which would wedge every later request on that row.
		message = strings.ToValidUTF8(message[:256], "")
	}
	return message
}

// partitionOutbox splits claimed items into events and at most maxRequests
// request items. Excess requests are returned so the caller can release them
// and send them in a later bounded envelope.
func partitionOutbox(items []store.NodeSyncOutboxItem, maxRequests int) (events, requests, overflow []store.NodeSyncOutboxItem) {
	for _, item := range items {
		if !item.Request {
			events = append(events, item)
			continue
		}
		if len(requests) >= maxRequests {
			overflow = append(overflow, item)
			continue
		}
		requests = append(requests, item)
	}
	return events, requests, overflow
}

func inboxIDs(items []store.NodeSyncInboxItem) []string {
	ids := make([]string, 0, len(items))
	for _, item := range items {
		ids = append(ids, item.ItemID)
	}
	return ids
}

func outboxIDs(items []store.NodeSyncOutboxItem) []string {
	ids := make([]string, 0, len(items))
	for _, item := range items {
		ids = append(ids, item.EventID)
	}
	return ids
}

func sleepCtx(ctx context.Context, delay time.Duration) bool {
	if delay <= 0 {
		return ctx.Err() == nil
	}
	timer := time.NewTimer(delay)
	defer timer.Stop()
	select {
	case <-ctx.Done():
		return false
	case <-timer.C:
		return true
	}
}
