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

// sessionRevokedKind is the only revocation kind this node applies.
const sessionRevokedKind = "session_revoked"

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

// Fence is the durable local state the client owns.
type Fence interface {
	RevocationCursor(ctx context.Context) (int64, time.Time, error)
	FenceRevocations(ctx context.Context, entries []store.RevocationEntry) error
	AdvanceRevocationCursor(ctx context.Context, seq int64, at time.Time) error
}

// Applier closes the live connections of one fenced session. It runs only after
// the fence commit, so a racing admission is already refused.
type Applier interface {
	EndRevokedSession(ctx context.Context, sessionID string, revision int64) error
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
	cfg     Config
	fence   Fence
	applier Applier
	logger  *slog.Logger
	http    *http.Client

	syncedAt atomic.Int64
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
	return now.Sub(time.UnixMilli(syncedAt)) <= c.cfg.FreshWindow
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

// Sync applies one bounded page. The fence commits before any connection is
// closed, and the cursor advances only after every close succeeds.
func (c *Client) Sync(ctx context.Context) error {
	since, _, err := c.fence.RevocationCursor(ctx)
	if err != nil {
		return err
	}
	// Cloud assigns the sequence at INSERT time, so a slow transaction can
	// commit a lower sequence after a later one was already observed. Re-read a
	// bounded overlap and rely on the idempotent fence so such an entry is not
	// skipped permanently.
	readFrom := since - revocationOverlap
	if readFrom < 0 {
		readFrom = 0
	}
	entries, next, err := c.fetch(ctx, readFrom)
	if err != nil {
		return err
	}
	known := entries[:0]
	for _, entry := range entries {
		if entry.Kind != sessionRevokedKind {
			// Forward compatibility: an unknown kind must not wedge the cursor
			// and expire freshness fleet-wide. Log it and move on.
			c.logger.Warn("revocations: unknown kind skipped", "kind", entry.Kind, "target", entry.TargetID)
			continue
		}
		known = append(known, entry)
	}
	entries = known
	if len(entries) > 0 {
		if err := c.fence.FenceRevocations(ctx, entries); err != nil {
			return fmt.Errorf("revocations: commit fence: %w", err)
		}
		for _, entry := range entries {
			if c.applier == nil {
				continue
			}
			if err := c.applier.EndRevokedSession(ctx, entry.TargetID, entry.MinRevision); err != nil {
				return fmt.Errorf("revocations: close session: %w", err)
			}
		}
	}
	now := c.cfg.Now()
	if err := c.fence.AdvanceRevocationCursor(ctx, next, now); err != nil {
		return fmt.Errorf("revocations: advance cursor: %w", err)
	}
	c.syncedAt.Store(now.UnixMilli())
	return nil
}

func (c *Client) fetch(ctx context.Context, since int64) ([]store.RevocationEntry, int64, error) {
	endpoint, err := url.Parse(strings.TrimRight(c.cfg.BaseURL, "/") + "/api/v1/nodes/revocations")
	if err != nil {
		return nil, since, err
	}
	query := endpoint.Query()
	query.Set("nodeId", c.cfg.NodeID)
	query.Set("since", strconv.FormatInt(since, 10))
	query.Set("limit", strconv.Itoa(pageSize))
	endpoint.RawQuery = query.Encode()
	request, err := http.NewRequestWithContext(ctx, http.MethodGet, endpoint.String(), nil)
	if err != nil {
		return nil, since, err
	}
	request.Header.Set("Authorization", "Bearer "+c.cfg.Token)
	request.Header.Set("Accept", "application/json")
	response, err := c.http.Do(request)
	if err != nil {
		return nil, since, fmt.Errorf("revocations: request: %w", err)
	}
	defer func() { _ = response.Body.Close() }()
	if response.StatusCode != http.StatusOK {
		return nil, since, fmt.Errorf("revocations: endpoint returned %d", response.StatusCode)
	}
	var page struct {
		Entries []struct {
			Seq         int64  `json:"seq"`
			Kind        string `json:"kind"`
			TargetID    string `json:"targetId"`
			MinRevision int64  `json:"minRevision"`
		} `json:"entries"`
		Next int64 `json:"next"`
	}
	raw, err := io.ReadAll(io.LimitReader(response.Body, maxBody))
	if err != nil {
		return nil, since, err
	}
	if err := json.Unmarshal(raw, &page); err != nil {
		return nil, since, fmt.Errorf("revocations: decode page: %w", err)
	}
	entries := make([]store.RevocationEntry, 0, len(page.Entries))
	for _, entry := range page.Entries {
		entries = append(entries, store.RevocationEntry{
			Seq: entry.Seq, Kind: entry.Kind, TargetID: entry.TargetID, MinRevision: entry.MinRevision,
		})
	}
	next := page.Next
	if next < since {
		return nil, since, errors.New("revocations: cursor moved backwards")
	}
	return entries, next, nil
}
