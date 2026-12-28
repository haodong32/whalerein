package main

import (
	"context"
	"log/slog"
	"net"
	"net/http"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/admission"
	"github.com/whalerein/whalerein/services/access/internal/diagnostics"
	"github.com/whalerein/whalerein/services/access/internal/ws"
)

// openAdminListener starts the loopback-only Standalone management listener.
// It is the second additional listener in the process (the metrics listener is
// the first) and follows the same bounded-server shape. An empty address with a
// nil handler means "no admin plane", which is the External mode shape.
func openAdminListener(address string, handler http.Handler) (*http.Server, net.Listener, error) {
	if address == "" || handler == nil {
		return nil, nil, nil
	}
	listener, err := net.Listen("tcp", address)
	if err != nil {
		return nil, nil, err
	}
	return &http.Server{
		Handler:           handler,
		ReadHeaderTimeout: 5 * time.Second,
		ReadTimeout:       30 * time.Second,
		WriteTimeout:      30 * time.Second,
		IdleTimeout:       60 * time.Second,
	}, listener, nil
}

// standalonePresence adapts the in-process WebSocket registry to the admin
// plane's presence seam. It reads live connections only; the database remains
// the authority for whether a Host is enrolled or disabled.
type standalonePresence struct {
	server    *ws.Server
	admission *admission.Service
	logger    *slog.Logger
	masker    *diagnostics.Masker
}

func (p standalonePresence) IsHostOnline(ctx context.Context, hostID string) bool {
	return p.server.IsHostOnline(ctx, hostID)
}

func (p standalonePresence) DeviceOnline(deviceID string) bool {
	return len(p.server.DeviceConnections(deviceID)) > 0
}

func (p standalonePresence) KickHost(hostID string) int {
	if p.admission != nil {
		if err := p.admission.ReconcileHost(context.Background(), hostID); err != nil && p.logger != nil {
			hostLabel := hostID
			if p.masker != nil {
				hostLabel = p.masker.Host(hostID)
			}
			p.logger.Warn("host revoke admission reconcile failed; hot cache invalidated",
				"host", hostLabel, "error", err.Error())
		}
	}
	kicked := p.server.KickHost(hostID)
	p.server.DropHostScope(func(pr ws.Principal) bool { return pr.Kind == ws.KindDevice }, hostID)
	return kicked
}
