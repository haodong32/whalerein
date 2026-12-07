package route

import (
	"context"
	"crypto/sha256"
	"errors"
	"fmt"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	accesssync "github.com/whalerein/whalerein/services/access/internal/sync"
	"google.golang.org/protobuf/encoding/protojson"
)

// SyncControl implements ControlClient over the durable node sync channel.
// Attach, close and inventory are node-originated push events; the hello
// replaces the old registration call.
type SyncControl struct {
	Client *accesssync.Client
	// Timeout bounds one push round trip. Zero uses the client's configured
	// push timeout.
	Timeout time.Duration
}

func (s *SyncControl) timeout() time.Duration {
	if s.Timeout > 0 {
		return s.Timeout
	}
	return s.Client.PushTimeout()
}

// Register is a no-op: the sync hello registers the incarnation on the first
// request, so the early-attach bootstrap retry no longer needs a separate
// registration call.
func (s *SyncControl) Register(context.Context) error {
	return nil
}

// Attach forwards one verified Host route proof and maps the durable attach
// receipt to the same success/refusal contract the old control client used.
func (s *SyncControl) Attach(ctx context.Context, attach *whalereinv1.HostRouteAttach) error {
	if attach == nil || attach.GetHostId() == "" {
		return errors.New("route: attach scope is required")
	}
	if s == nil || s.Client == nil {
		return errors.New("route: sync client is not configured")
	}
	key := fmt.Sprintf("host_route_attach:%s:%s:%s:%d",
		attach.GetNodeId(), attach.GetIncarnation(), attach.GetHostId(), attach.GetGeneration())
	result, err := s.Client.PushEvent(ctx, accesssync.KindHostRouteAttach,
		&whalereinv1.NodeSyncPayload{Body: &whalereinv1.NodeSyncPayload_HostRouteAttach{
			HostRouteAttach: attach,
		}}, key, s.timeout())
	if err != nil {
		return err
	}
	return attachResult(result)
}

func attachResult(result *whalereinv1.NodeSyncEventResult) error {
	if result == nil {
		return errors.New("route: attach result is missing")
	}
	receipt := result.GetReceipt().GetRouteAttachReceipt()
	if receipt != nil {
		switch receipt.GetOutcome() {
		case whalereinv1.RouteOutcome_ROUTE_COMMITTED, whalereinv1.RouteOutcome_ROUTE_IDEMPOTENT:
			return nil
		}
		return refusalError(receipt.GetReason(), receipt.GetErrorCode().String())
	}
	if result.GetStatus() == accesssync.EventResultApplied {
		return errors.New("route: attach receipt is missing")
	}
	return refusalError(result.GetError(), result.GetStatus())
}

func refusalError(reason, detail string) error {
	switch {
	case reason != "" && detail != "":
		return fmt.Errorf("%w: %s (%s)", ErrRouteAttachRefused, reason, detail)
	case reason != "":
		return fmt.Errorf("%w: %s", ErrRouteAttachRefused, reason)
	case detail != "":
		return fmt.Errorf("%w (%s)", ErrRouteAttachRefused, detail)
	default:
		return ErrRouteAttachRefused
	}
}

// Close forwards one terminal Host route close. A definitive refusal is an
// error, so the caller keeps its terminal route for inventory reconciliation.
func (s *SyncControl) Close(ctx context.Context, close *whalereinv1.HostRouteClose) error {
	if close == nil || close.GetHostId() == "" {
		return errors.New("route: close scope is required")
	}
	if s == nil || s.Client == nil {
		return errors.New("route: sync client is not configured")
	}
	key := fmt.Sprintf("host_route_close:%s:%s:%s:%d",
		close.GetNodeId(), close.GetIncarnation(), close.GetHostId(), close.GetGeneration())
	result, err := s.Client.PushEvent(ctx, accesssync.KindHostRouteClose,
		&whalereinv1.NodeSyncPayload{Body: &whalereinv1.NodeSyncPayload_HostRouteClose{
			HostRouteClose: close,
		}}, key, s.timeout())
	if err != nil {
		return err
	}
	if receipt := result.GetReceipt().GetRouteCloseReceipt(); receipt != nil {
		switch receipt.GetOutcome() {
		case whalereinv1.RouteOutcome_ROUTE_COMMITTED, whalereinv1.RouteOutcome_ROUTE_IDEMPOTENT:
			return nil
		}
		return fmt.Errorf("route: close refused: %s", refusalDetail(receipt.GetReason(), result.GetError()))
	}
	if result.GetStatus() == accesssync.EventResultApplied {
		return nil
	}
	return fmt.Errorf("route: close refused: %s", refusalDetail(result.GetError(), result.GetStatus()))
}

// Inventory reports terminal routes Access knows about and returns Cloud's
// durable acknowledgement. The event id is derived from the exact inventory,
// so a retry after a response loss replays the same receipt.
func (s *SyncControl) Inventory(ctx context.Context, nodeID, incarnation string, routes []*whalereinv1.HostRoute) (*whalereinv1.NodeInventoryAck, error) {
	if nodeID == "" || incarnation == "" {
		return nil, errors.New("route: inventory scope is required")
	}
	if s == nil || s.Client == nil {
		return nil, errors.New("route: sync client is not configured")
	}
	inventory := &whalereinv1.NodeInventory{
		NodeId: nodeID, Incarnation: incarnation, Routes: routes,
	}
	key, err := inventoryKey(inventory)
	if err != nil {
		return nil, err
	}
	result, err := s.Client.PushEvent(ctx, accesssync.KindRouteInventory,
		&whalereinv1.NodeSyncPayload{Body: &whalereinv1.NodeSyncPayload_RouteInventory{
			RouteInventory: inventory,
		}}, key, s.timeout())
	if err != nil {
		return nil, err
	}
	if result.GetStatus() != accesssync.EventResultApplied {
		return nil, fmt.Errorf("route: inventory refused: %s", refusalDetail(result.GetError(), result.GetStatus()))
	}
	ack := result.GetReceipt().GetRouteInventoryAck()
	if ack == nil {
		return nil, errors.New("route: inventory acknowledgement is missing")
	}
	return ack, nil
}

func inventoryKey(inventory *whalereinv1.NodeInventory) (string, error) {
	if inventory == nil {
		return "", errors.New("route: inventory is required")
	}
	raw, err := protojson.Marshal(inventory)
	if err != nil {
		return "", fmt.Errorf("route: encode inventory: %w", err)
	}
	sum := sha256.Sum256(raw)
	return fmt.Sprintf("route_inventory:%x", sum), nil
}

func refusalDetail(reason, fallback string) string {
	if reason != "" {
		return reason
	}
	if fallback != "" {
		return fallback
	}
	return "no reason given"
}
