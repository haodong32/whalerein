package main

import (
	"io"
	"log/slog"
	"testing"

	"github.com/whalerein/whalerein/services/access/internal/config"
)

func TestNewSessionAlertForwarderRequiresCloudControl(t *testing.T) {
	logger := slog.New(slog.NewTextHandler(io.Discard, nil))
	client, err := newSessionAlertForwarder(config.Config{}, false, logger)
	if err != nil || client != nil {
		t.Fatalf("disabled forwarder = %v, %v", client, err)
	}

	cfg := config.Config{}
	cfg.External.ControlURL = "https://central.example"
	cfg.External.NodeToken = "node-token"
	client, err = newSessionAlertForwarder(cfg, true, logger)
	if err != nil || client == nil {
		t.Fatalf("forwarder = %v, %v", client, err)
	}

	cfg.External.ControlURL = "not-a-url"
	if _, err := newSessionAlertForwarder(cfg, true, logger); err == nil {
		t.Fatal("invalid control URL accepted")
	}
}
