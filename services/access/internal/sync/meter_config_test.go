package sync

import (
	"context"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/config"
)

func TestNewFromConfigUsesTheHealthProviderAndMeterCadence(t *testing.T) {
	cfg := externalSyncConfig()
	cfg.External.Meter.Enabled = true
	cfg.External.Meter.ReportInterval = config.Duration(15 * time.Second)
	cfg.External.Meter.NICScope = config.DefaultMeterNICScopeContainer
	provided := func(context.Context) Health {
		return Health{
			Ready: true, BootID: "boot-1", NICInterface: "eth0", NICScope: "container",
			NICTxBytes: 11, NICRxBytes: 22,
		}
	}
	client, err := NewFromConfig(cfg, "test", newTestStore(t), nil, nil, provided)
	if err != nil || client == nil {
		t.Fatalf("client = %v err = %v", client, err)
	}
	if client.ReportInterval() != 15*time.Second {
		t.Fatalf("report interval = %s", client.ReportInterval())
	}
	health := client.health(context.Background())
	if health.GetBootId() != "boot-1" || health.GetNicInterface() != "eth0" ||
		health.GetNicScope() != "container" || health.GetNicTxBytes() != 11 || health.GetNicRxBytes() != 22 {
		t.Fatalf("health = %v", health)
	}
	hello := client.nextHello()
	if hello == nil || hello.GetNicScope() != "container" {
		t.Fatalf("hello = %v", hello)
	}
}

func TestNewFromConfigKeepsSyncCadenceWhenTheMeterIsDisabled(t *testing.T) {
	cfg := externalSyncConfig()
	cfg.External.Meter.Enabled = false
	cfg.External.Meter.ReportInterval = config.Duration(20 * time.Second)
	cfg.External.Sync.ReportInterval = config.Duration(35 * time.Second)
	client, err := NewFromConfig(cfg, "test", newTestStore(t), nil, nil)
	if err != nil || client == nil {
		t.Fatalf("client = %v err = %v", client, err)
	}
	if client.ReportInterval() != 35*time.Second {
		t.Fatalf("report interval = %s", client.ReportInterval())
	}
	if client.config.NICScope != config.DefaultMeterNICScopeHost {
		t.Fatalf("nic scope = %q", client.config.NICScope)
	}
}
