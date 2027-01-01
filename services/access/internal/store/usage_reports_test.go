package store_test

import (
	"context"
	"path/filepath"
	"reflect"
	"testing"

	"github.com/whalerein/whalerein/services/access/internal/store"
)

func TestSQLitePendingUsageReportSurvivesReopen(t *testing.T) {
	ctx := context.Background()
	path := filepath.Join(t.TempDir(), "access.db")
	data, err := store.Open(ctx, path)
	if err != nil {
		t.Fatal(err)
	}
	if err := data.Migrate(ctx); err != nil {
		data.Close()
		t.Fatal(err)
	}
	if _, ok, err := data.PendingUsageReport(ctx); err != nil || ok {
		t.Fatalf("fresh pending = %v, %v; want none", ok, err)
	}
	want := store.PendingUsageReport{
		Incarnation: "abcdef12", Seq: 7,
		Samples: []store.PendingUsageSample{{
			WorkspaceID: "ws-1", Meter: "relay", BytesIn: 100, BytesOut: 20,
			WindowStartUnixMs: 1803124800000, WindowEndUnixMs: 1803124860000,
		}},
	}
	if err := data.SavePendingUsageReport(ctx, want); err != nil {
		t.Fatal(err)
	}
	data.Close()

	reopened, err := store.Open(ctx, path)
	if err != nil {
		t.Fatal(err)
	}
	defer reopened.Close()
	if err := reopened.Migrate(ctx); err != nil {
		t.Fatal(err)
	}
	got, ok, err := reopened.PendingUsageReport(ctx)
	if err != nil || !ok {
		t.Fatalf("pending after reopen = %+v, %v, %v", got, ok, err)
	}
	if !reflect.DeepEqual(got, want) {
		t.Fatalf("pending = %+v, want %+v", got, want)
	}
	if err := reopened.DeletePendingUsageReport(ctx); err != nil {
		t.Fatal(err)
	}
	if _, ok, err := reopened.PendingUsageReport(ctx); err != nil || ok {
		t.Fatalf("pending after delete = %v, %v; want none", ok, err)
	}
}

func TestSQLiteRotateUsageIncarnationRebasesPendingBatch(t *testing.T) {
	ctx := context.Background()
	data, err := store.Open(ctx, filepath.Join(t.TempDir(), "access.db"))
	if err != nil {
		t.Fatal(err)
	}
	defer data.Close()
	if err := data.Migrate(ctx); err != nil {
		t.Fatal(err)
	}
	pending := store.PendingUsageReport{
		Incarnation: "abcdef12", Seq: 7,
		Samples: []store.PendingUsageSample{{
			WorkspaceID: "ws-1", Meter: "relay", BytesIn: 100, BytesOut: 20,
			WindowStartUnixMs: 1803124800000, WindowEndUnixMs: 1803124860000,
		}},
	}
	if err := data.SavePendingUsageReport(ctx, pending); err != nil {
		t.Fatal(err)
	}
	rotated, err := data.RotateUsageReportIncarnation(ctx)
	if err != nil || rotated == pending.Incarnation {
		t.Fatalf("rotation = %q, %v", rotated, err)
	}
	got, ok, err := data.PendingUsageReport(ctx)
	if err != nil || !ok {
		t.Fatalf("pending after rotation = %+v, %v, %v", got, ok, err)
	}
	if got.Incarnation != rotated || got.Seq != 1 {
		t.Fatalf("pending identity after rotation = (%q, %d), want (%q, 1)", got.Incarnation, got.Seq, rotated)
	}
	if !reflect.DeepEqual(got.Samples, pending.Samples) {
		t.Fatalf("pending samples changed on rotation: %+v", got.Samples)
	}
}
