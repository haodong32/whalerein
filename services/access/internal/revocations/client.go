// Package revocations consumes Central's monotonic revocation log.
//
// One authenticated read is the only Cloud-to-Access revoke channel. The node
// persists a cursor, commits the local fence before it closes the matching
// connections, and refuses new managed sessions when it cannot prove the
// cursor is fresh. There is no outbox, digest or acknowledgement.
package revocations

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"log/slog"
	"net/http"
	"net/url"
	"strconv"
	"strings"
	"sync/atomic"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/store"
)

// revocationOverlap re-reads a bounded window behind the durable cursor so a
// lower sequence that commits after a higher one cannot be skipped.
const revocationOverlap int64 = 100

// Revocation kinds applied by this node.
const (
	sessionRevokedKind = "session_revoked"
	hostRemovedKind    = "host_removed"
	deviceRevokedKind  = "device_revoked"
	// deviceClearedKind is emitted by client-key rotation to remove the
	// Host-scoped Device tombstone so the rotated installation can re-pair.
	deviceClearedKind = "device_cleared"
)

const (
	// DefaultInterval is the pull cadence. It is shorter than the freshness
	// window so a transient failure never immediately fences every login.
	DefaultInterval = 5 * time.Second
	// DefaultFreshWindow is how long a proven cursor stays usable. A node that
	// cannot refresh it within this window fails closed.
	DefaultFreshWindow = 60 * time.Second
	// DefaultTimeout bounds one page request.
	DefaultTimeout = 10 * time.Second
	// pageSize is the bounded page requested from Central.
	pageSize = 256
	// maxBody bounds one page response.
	maxBody = 1 << 20
)

// ErrUnavailable reports an incompletely configured client.
var ErrUnavailable = errors.New("revocations: client is not configured")

// ErrRevocationGap reports that Central compacted the revocation log past this
// node's durable cursor, so at least one permanent revocation was deleted
// before the node observed it. This includes a cursor that is still 0 after an
// earlier sync proved an empty log current: the node may already hold grants
// and sessions, so only a database that never completed a sync is treated as a
// fresh baseline. The page is refused without advancing the cursor or the
// freshness timestamp; the node fails closed until its database is rebuilt and
// can no longer admit the removed Host or revoked Device.
var ErrRevocationGap = errors.New("revocations: log was compacted past the local cursor")

// Fence is the durable local state the client owns.
type Fence interface {
	RevocationCursor(ctx context.Context) (int64, time.Time, error)
	// RevocationEverSynced reports whether this node ever completed a sync and
	// proved its cursor current. It separates a database that has never synced
	// (cursor 0 is its initial state) from a node that proved an empty cursor 0
	// current and later missed revocations Central purged. The latch is durable
	// and must survive freshness invalidation; only a rebuilt database clears it.
	RevocationEverSynced(ctx context.Context) (bool, error)
	FenceRevocations(ctx context.Context, entries []store.RevocationEntry) error
	// AdvanceRevocationCursor commits a proven-current cursor after a complete
	// drain: it moves the cursor forward and marks it fresh at the supplied time.
	AdvanceRevocationCursor(ctx context.Context, seq int64, at time.Time) error
	// AdvanceRevocationCursorProgress moves the cursor forward for a page while
	// leaving freshness stale; a later page failure or page-bound stop must not
	// report a current cursor.
	AdvanceRevocationCursorProgress(ctx context.Context, seq int64) error
	// InvalidateRevocationFreshness clears the proven-current marker without
	// changing the cursor, so a compaction gap fails closed immediately.
	InvalidateRevocationFreshness(ctx context.Context) error
	// AppliedCommandSequences returns the durable command-entry sequences
	// already applied that remain inside the overlap window starting at
	// keepFrom. Entries below keepFrom can no longer be re-read and may be
	// pruned by the implementation.
	AppliedCommandSequences(ctx context.Context, keepFrom int64) ([]int64, error)
	// MarkCommandSequence durably records one command entry sequence after its
	// mutation succeeded and before the cursor advances past it. A crash before
	// this call replays the command (never skips it); a crash after it skips
	// only work that already committed.
	MarkCommandSequence(ctx context.Context, seq int64) error
}

// Applier closes the live connections of one fenced session. It runs only after
// the fence commit, so a racing admission is already refused.
type Applier interface {
	EndRevokedSession(ctx context.Context, sessionID string, revision int64) error
}

// CommandApplier optionally enforces durable Host removals and Device grant
// revocations carried on the same monotonic revocation log.
type CommandApplier interface {
	RemoveHostFromLog(ctx context.Context, hostID, operationID string, targetJSON json.RawMessage) error
	RevokeDeviceFromLog(ctx context.Context, workspaceID, hostID, deviceID string) error
	ClearDeviceRevocationFromLog(ctx context.Context, workspaceID, hostID, deviceID string, minKeyGeneration int64) error
}

// Config wires the client.
type Config struct {
	BaseURL     string
	Token       string
	NodeID      string
	Interval    time.Duration
	FreshWindow time.Duration
	Timeout     time.Duration
	Now         func() time.Time
	HTTP        *http.Client
}

// Client polls the revocation log and tracks cursor freshness.
type Client struct {
	cfg            Config
	fence          Fence
	applier        Applier
	commandApplier CommandApplier
	onApplied      func()
	logger         *slog.Logger
	http           *http.Client

	syncedAt atomic.Int64
}

// SetCommandApplier installs the optional Host-removal and Device-revocation
// applier and an optional callback triggered when any entry is enforced.
func (c *Client) SetCommandApplier(applier CommandApplier, onApplied func()) {
	if c == nil {
		return
	}
	c.commandApplier = applier
	c.onApplied = onApplied
}

// New validates the client and seeds freshness from the durable cursor.
func New(ctx context.Context, cfg Config, fence Fence, applier Applier, logger *slog.Logger) (*Client, error) {
	if strings.TrimSpace(cfg.BaseURL) == "" || cfg.Token == "" || cfg.NodeID == "" {
		return nil, ErrUnavailable
	}
	if fence == nil {
		return nil, fmt.Errorf("%w: fence is required", ErrUnavailable)
	}
	if cfg.Interval <= 0 {
		cfg.Interval = DefaultInterval
	}
	if cfg.FreshWindow <= 0 {
		cfg.FreshWindow = DefaultFreshWindow
	}
	if cfg.Timeout <= 0 {
		cfg.Timeout = DefaultTimeout
	}
	if cfg.Now == nil {
		cfg.Now = func() time.Time { return time.Now().UTC() }
	}
	if cfg.HTTP == nil {
		cfg.HTTP = &http.Client{Timeout: cfg.Timeout}
	}
	if logger == nil {
		logger = slog.Default()
	}
	client := &Client{cfg: cfg, fence: fence, applier: applier, logger: logger, http: cfg.HTTP}
	if _, syncedAt, err := fence.RevocationCursor(ctx); err == nil && syncedAt.UnixMilli() > 0 {
		client.syncedAt.Store(syncedAt.UnixMilli())
	}
	return client, nil
}

// Fresh reports whether this node proved its cursor current recently enough to
// admit a new managed session.
func (c *Client) Fresh(now time.Time) bool {
	if c == nil {
		return false
	}
	syncedAt := c.syncedAt.Load()
	if syncedAt <= 0 {
		return false
	}
	elapsed := now.Sub(time.UnixMilli(syncedAt))
	// A clock rollback makes elapsed negative. That cannot prove the cursor is
	// current within the window, so fail closed until a sync establishes a
	// fresh timestamp again.
	return elapsed >= 0 && elapsed <= c.cfg.FreshWindow
}

// Run polls until the context ends. The first poll runs immediately so a
// restarted node does not refuse logins longer than one request.
func (c *Client) Run(ctx context.Context) {
	ticker := time.NewTicker(c.cfg.Interval)
	defer ticker.Stop()
	for {
		if err := c.Sync(ctx); err != nil && ctx.Err() == nil {
			c.logger.Warn("revocation sync failed", "error", err.Error())
		}
		select {
		case <-ctx.Done():
			return
		case <-ticker.C:
		}
	}
}

// Sync drains bounded pages from Central. The fence commits before any
// connection is closed, and the cursor advances only after every close
// succeeds. A page that completes the drain commits a fresh cursor; when a full
// page leaves more entries due, cursor progress is still persisted for crash
// recovery but freshness is cleared, so a later page failure or the per-sync
// page bound cannot report a current cursor while the log is not fully drained.
func (c *Client) Sync(ctx context.Context) error {
	since, _, err := c.fence.RevocationCursor(ctx)
	if err != nil {
		return err
	}
	// Cursor 0 is ambiguous: it is both the initial state of a brand-new
	// database and the proven-current state of a node that synced an empty log
	// before it admitted any grant or session. Only a node that never completed
	// a sync may treat a compaction watermark as its baseline; a previously
	// synced zero cursor that missed purged entries must fail closed like any
	// other compacted cursor.
	everSynced, err := c.fence.RevocationEverSynced(ctx)
	if err != nil {
		return fmt.Errorf("revocations: read sync latch: %w", err)
	}
	// Cloud assigns the sequence at INSERT time, so a slow transaction can
	// commit a lower sequence after a later one was already observed. Re-read a
	// bounded overlap and rely on the idempotent fence so such an entry is not
	// skipped permanently.
	readFrom := since - revocationOverlap
	if readFrom < 0 {
		readFrom = 0
	}
	// Command entries are not safe to replay after the target state advances
	// (a Host can be re-added and a rotated installation can re-pair inside the
	// overlap window). Load the durable ledger of command sequences already
	// applied; re-reads skip those entries, while a late-committing lower
	// sequence not yet in the ledger is still applied and recorded.
	appliedCommands := make(map[int64]bool)
	appliedSequences, err := c.fence.AppliedCommandSequences(ctx, readFrom)
	if err != nil {
		return fmt.Errorf("revocations: load applied command sequences: %w", err)
	}
	for _, seq := range appliedSequences {
		appliedCommands[seq] = true
	}
	const maxPagesPerSync = 16
	appliedNew := false
	// progressCursor is the highest sequence this node actually applied.
	// Unlike since, which may be raised to a fresh-node compaction baseline for
	// the gap check, it must never move ahead of processed entries: crash
	// recovery resumes from it, and the bounded overlap re-read cannot cover an
	// arbitrary jump. Retained entries below a fresh-node watermark are applied
	// across pages, so persisting the watermark here would let a later failure
	// skip the entries between the last applied page and the watermark.
	progressCursor := since
	for attempt := 0; attempt < maxPagesPerSync; attempt++ {
		page, err := c.fetch(ctx, readFrom)
		if err != nil {
			return err
		}
		// A compaction watermark past the cursor proves an entry was permanently
		// deleted before this node applied it. Refuse the page: advancing the
		// cursor or syncedAt here would report a fresh, complete fence while the
		// removed Host or revoked Device stays admitted.
		//
		// The one exception is a database that has never completed a sync: no
		// managed Host, grant or session can be admitted before a fresh cursor,
		// so entries purged before its first sync predate anything it could
		// protect. Baseline the cursor at the watermark so later compactions are
		// still detected; retained entries (including any below the watermark)
		// are still applied by the loop below. The durable latch, not a zero
		// cursor alone, identifies that database: an interrupted baseline may
		// have persisted applied progress while the latch is still unset, and
		// it must continue past the same watermark rather than fail closed.
		//
		// Do not infer gaps from seq continuity: PostgreSQL bigserial rollbacks
		// and environment-filtered pages legitimately leave unused sequence IDs.
		if page.CompactedThrough > since {
			if !everSynced {
				since = page.CompactedThrough
			} else {
				// The local cursor cannot prove completeness: clear freshness now
				// (in memory and durably) without advancing the cursor, so Host
				// reconnects and session permit admission fail closed immediately.
				c.syncedAt.Store(0)
				if invalidateErr := c.fence.InvalidateRevocationFreshness(ctx); invalidateErr != nil {
					c.logger.Warn("revocations: clear freshness after compaction gap failed", "error", invalidateErr.Error())
				}
				return fmt.Errorf("%w: cursor=%d compactedThrough=%d",
					ErrRevocationGap, since, page.CompactedThrough)
			}
		}
		rawEntries := page.Entries
		next := page.Next
		var sessionEntries []store.RevocationEntry
		for _, entry := range rawEntries {
			switch entry.Kind {
			case sessionRevokedKind:
				sessionEntries = append(sessionEntries, store.RevocationEntry{
					Seq: entry.Seq, Kind: entry.Kind, TargetID: entry.TargetID, MinRevision: entry.MinRevision,
				})
				if entry.Seq > since {
					appliedNew = true
				}
			case hostRemovedKind:
				if c.commandApplier == nil {
					// Without an applier the removal can never be enforced. Refuse
					// the page instead of advancing the cursor past it.
					return fmt.Errorf("%w: %s entry at seq %d has no command applier",
						ErrUnavailable, entry.Kind, entry.Seq)
				}
				if appliedCommands[entry.Seq] {
					if entry.Seq > since {
						appliedNew = true
					}
					continue
				}
				var payload struct {
					OperationID string          `json:"operationId"`
					Target      json.RawMessage `json:"target"`
				}
				if err := json.Unmarshal(entry.Payload, &payload); err != nil {
					return fmt.Errorf("revocations: invalid host_removed payload at seq %d: %w", entry.Seq, err)
				}
				if err := c.commandApplier.RemoveHostFromLog(ctx, entry.TargetID, payload.OperationID, payload.Target); err != nil {
					return fmt.Errorf("revocations: remove host: %w", err)
				}
				if err := c.fence.MarkCommandSequence(ctx, entry.Seq); err != nil {
					return fmt.Errorf("revocations: record applied host_removed at seq %d: %w", entry.Seq, err)
				}
				appliedCommands[entry.Seq] = true
				if entry.Seq > since {
					appliedNew = true
				}
			case deviceRevokedKind:
				if c.commandApplier == nil {
					return fmt.Errorf("%w: %s entry at seq %d has no command applier",
						ErrUnavailable, entry.Kind, entry.Seq)
				}
				if appliedCommands[entry.Seq] {
					if entry.Seq > since {
						appliedNew = true
					}
					continue
				}
				var payload struct {
					WorkspaceID string `json:"workspaceId"`
					HostID      string `json:"hostId"`
					DeviceID    string `json:"deviceId"`
				}
				if err := json.Unmarshal(entry.Payload, &payload); err != nil {
					return fmt.Errorf("revocations: invalid device_revoked payload at seq %d: %w", entry.Seq, err)
				}
				if err := c.commandApplier.RevokeDeviceFromLog(ctx, payload.WorkspaceID, payload.HostID, payload.DeviceID); err != nil {
					return fmt.Errorf("revocations: revoke device: %w", err)
				}
				if err := c.fence.MarkCommandSequence(ctx, entry.Seq); err != nil {
					return fmt.Errorf("revocations: record applied device_revoked at seq %d: %w", entry.Seq, err)
				}
				appliedCommands[entry.Seq] = true
				if entry.Seq > since {
					appliedNew = true
				}
			case deviceClearedKind:
				if c.commandApplier == nil {
					return fmt.Errorf("%w: %s entry at seq %d has no command applier",
						ErrUnavailable, entry.Kind, entry.Seq)
				}
				if appliedCommands[entry.Seq] {
					if entry.Seq > since {
						appliedNew = true
					}
					continue
				}
				var payload struct {
					WorkspaceID string `json:"workspaceId"`
					HostID      string `json:"hostId"`
					DeviceID    string `json:"deviceId"`
				}
				if err := json.Unmarshal(entry.Payload, &payload); err != nil {
					return fmt.Errorf("revocations: invalid device_cleared payload at seq %d: %w", entry.Seq, err)
				}
				if err := c.commandApplier.ClearDeviceRevocationFromLog(ctx, payload.WorkspaceID, payload.HostID, payload.DeviceID, entry.MinRevision); err != nil {
					return fmt.Errorf("revocations: clear device revocation: %w", err)
				}
				if err := c.fence.MarkCommandSequence(ctx, entry.Seq); err != nil {
					return fmt.Errorf("revocations: record applied device_cleared at seq %d: %w", entry.Seq, err)
				}
				appliedCommands[entry.Seq] = true
				if entry.Seq > since {
					appliedNew = true
				}
			default:
				c.logger.Warn("revocations: unknown kind skipped", "kind", entry.Kind, "target", entry.TargetID)
			}
		}
		if len(sessionEntries) > 0 {
			if err := c.fence.FenceRevocations(ctx, sessionEntries); err != nil {
				return fmt.Errorf("revocations: commit fence: %w", err)
			}
			for _, entry := range sessionEntries {
				if c.applier == nil {
					continue
				}
				if err := c.applier.EndRevokedSession(ctx, entry.TargetID, entry.MinRevision); err != nil {
					return fmt.Errorf("revocations: close session: %w", err)
				}
			}
		}
		if next > progressCursor {
			progressCursor = next
		}
		if next > since {
			since = next
		}
		now := c.cfg.Now()
		// A full page whose next cursor moved forward means more entries may
		// remain. Persist cursor progress for restart recovery, but do not claim
		// a proven-current cursor yet: a later page can fail, or the per-sync
		// page bound can stop the drain with the log still incomplete.
		more := len(rawEntries) >= pageSize && next > readFrom
		if more {
			c.syncedAt.Store(0)
			if err := c.fence.AdvanceRevocationCursorProgress(ctx, progressCursor); err != nil {
				return fmt.Errorf("revocations: advance cursor progress: %w", err)
			}
			readFrom = next
			continue
		}
		if err := c.fence.AdvanceRevocationCursor(ctx, since, now); err != nil {
			return fmt.Errorf("revocations: advance cursor: %w", err)
		}
		c.syncedAt.Store(now.UnixMilli())
		break
	}
	if appliedNew && c.onApplied != nil {
		c.onApplied()
	}
	return nil
}

type logEntry struct {
	Seq         int64           `json:"seq"`
	Kind        string          `json:"kind"`
	TargetID    string          `json:"targetId"`
	MinRevision int64           `json:"minRevision"`
	Payload     json.RawMessage `json:"payload"`
}

// revocationPage is one decoded Central page. CompactedThrough is additive:
// an older Central omits it and the decoder leaves it zero, which keeps first
// syncs and test fixtures tolerant without weakening the gap rule above.
type revocationPage struct {
	Entries          []logEntry `json:"entries"`
	Next             int64      `json:"next"`
	CompactedThrough int64      `json:"compactedThrough"`
}

func (c *Client) fetch(ctx context.Context, since int64) (revocationPage, error) {
	endpoint, err := url.Parse(strings.TrimRight(c.cfg.BaseURL, "/") + "/api/v1/nodes/revocations")
	if err != nil {
		return revocationPage{}, err
	}
	query := endpoint.Query()
	query.Set("nodeId", c.cfg.NodeID)
	query.Set("since", strconv.FormatInt(since, 10))
	query.Set("limit", strconv.Itoa(pageSize))
	endpoint.RawQuery = query.Encode()
	request, err := http.NewRequestWithContext(ctx, http.MethodGet, endpoint.String(), nil)
	if err != nil {
		return revocationPage{}, err
	}
	request.Header.Set("Authorization", "Bearer "+c.cfg.Token)
	request.Header.Set("Accept", "application/json")
	response, err := c.http.Do(request)
	if err != nil {
		return revocationPage{}, fmt.Errorf("revocations: request: %w", err)
	}
	defer func() { _ = response.Body.Close() }()
	if response.StatusCode != http.StatusOK {
		return revocationPage{}, fmt.Errorf("revocations: endpoint returned %d", response.StatusCode)
	}
	var page revocationPage
	raw, err := io.ReadAll(io.LimitReader(response.Body, maxBody))
	if err != nil {
		return revocationPage{}, err
	}
	if err := json.Unmarshal(raw, &page); err != nil {
		return revocationPage{}, fmt.Errorf("revocations: decode page: %w", err)
	}
	if page.CompactedThrough < 0 {
		return revocationPage{}, errors.New("revocations: invalid compaction watermark")
	}
	if page.Next < since {
		return revocationPage{}, errors.New("revocations: cursor moved backwards")
	}
	return page, nil
}
