package broker

import (
	"context"
	"testing"
	"time"
)

func TestRunInvokesReadinessHookAfterTheSessionIsEstablished(t *testing.T) {
	session := newFakeSession()
	service := testService(t, &fakeConnector{sessions: []*fakeSession{session}})
	hookCalls := make(chan bool, 1)
	service.SetReadyHook(func(context.Context) error {
		hookCalls <- service.Ready()
		return nil
	})
	ctx, cancel := context.WithCancel(context.Background())
	done := make(chan error, 1)
	go func() { done <- service.Run(ctx) }()
	select {
	case ready := <-hookCalls:
		if !ready {
			t.Fatal("readiness hook ran before the session was ready")
		}
	case <-time.After(time.Second):
		cancel()
		t.Fatal("readiness hook not invoked")
	}
	cancel()
	select {
	case err := <-done:
		if err != nil {
			t.Fatal(err)
		}
	case <-time.After(time.Second):
		t.Fatal("run did not stop")
	}
}
