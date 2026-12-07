package main

import (
	"context"
	"testing"
)

func TestBlockSetReadinessRequiresTheFirstReconcile(t *testing.T) {
	if err := blockSetReadiness(func() bool { return false })(context.Background()); err == nil {
		t.Fatal("unreconciled block set reported ready")
	}
	if err := blockSetReadiness(func() bool { return true })(context.Background()); err != nil {
		t.Fatalf("reconciled block set reported unready: %v", err)
	}
}
