//go:build unix

package payload

import (
	"bytes"
	"context"
	"errors"
	"os"
	"path/filepath"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/store"
	"golang.org/x/sys/unix"
)

// A retry that installs a freshly verified staged body while an earlier Finish
// is still verifying the previous body must not let that Finish discard the
// replacement. A failed verification may clear only the exact staged path it
// was checking; otherwise the reservation loses its only finishable body and
// the next Finish reports ErrNotStaged even though the retry uploaded complete,
// validated bytes.
//
// The first staged file is replaced with a FIFO only as a deterministic gate:
// it blocks Finish inside its digest read after it has captured the first path,
// without a production test hook. The retry then stages the real body T2.
// Closing the gate yields EOF (a verification length mismatch) while T2 is the
// current staged entry.
func TestFailedFinishVerificationPreservesReplacementStagedBody(t *testing.T) {
	ctx := context.Background()
	now := time.Unix(1_700_000_000, 0).UTC()
	body := []byte("sealed-ciphertext")
	object := objectFixture(now)
	object.Length, object.Reserved, object.Digest = int64(len(body)), int64(len(body)), digestOf(body)
	db := &fakeStore{t: t}
	db.getFn = func(context.Context, string) (store.PayloadObject, error) { return object, nil }
	db.confirmFn = func(_ context.Context, id string, length int64, digest []byte, at time.Time) (store.PayloadObject, error) {
		if id != object.ObjectID || length != object.Length || !bytes.Equal(digest, object.Digest) {
			t.Fatalf("confirm id=%s length=%d digest=%x", id, length, digest)
		}
		ready := object
		ready.State = store.PayloadReady
		ready.Length = length
		ready.Digest = append([]byte(nil), digest...)
		ready.ReadyAt = &at
		return ready, nil
	}
	service := newTestService(t, db, testConfig(t.TempDir()), now)
	ref := Ref{ObjectID: object.ObjectID, HostID: object.HostID}
	if err := service.Write(ctx, ref, bytes.NewReader(body)); err != nil {
		t.Fatalf("initial Write: %v", err)
	}
	firstPath, ok := service.stagedPath(object.ObjectID)
	if !ok {
		t.Fatal("initial body was not staged")
	}
	// Replace the first body with a FIFO gate at the same staged path.
	if err := os.Remove(firstPath); err != nil {
		t.Fatalf("remove first staged body: %v", err)
	}
	if err := unix.Mkfifo(firstPath, 0o600); err != nil {
		t.Fatalf("mkfifo gate: %v", err)
	}

	finishErr := make(chan error, 1)
	go func() {
		_, err := service.Finish(ctx, ref)
		finishErr <- err
	}()
	// Opening the write end blocks until Finish has captured the first path and
	// opened the read end inside its digest verification.
	writerReady := make(chan *os.File, 1)
	go func() {
		writer, err := os.OpenFile(firstPath, os.O_WRONLY, 0)
		if err != nil {
			writerReady <- nil
			return
		}
		writerReady <- writer
	}()
	var writer *os.File
	select {
	case writer = <-writerReady:
		if writer == nil {
			t.Fatal("opening the FIFO writer end failed")
		}
	case <-time.After(5 * time.Second):
		t.Fatal("Finish did not reach the gated digest read")
	}

	// A retry stages and validates the real replacement body T2 while the first
	// Finish is still gated on the old path.
	retryErr := make(chan error, 1)
	go func() {
		retryErr <- service.Write(ctx, ref, bytes.NewReader(body))
	}()
	if err := <-retryErr; err != nil {
		t.Fatalf("retry Write: %v", err)
	}
	replacementPath, ok := service.stagedPath(object.ObjectID)
	if !ok || replacementPath == firstPath {
		t.Fatalf("retry did not install a replacement staged body: path=%q ok=%v first=%q", replacementPath, ok, firstPath)
	}
	if _, err := os.Stat(replacementPath); err != nil {
		t.Fatalf("replacement staged body missing: %v", err)
	}

	// Release the gate: the first Finish reads an empty body and fails
	// verification. Its failure must not clear the replacement mapping.
	if err := writer.Close(); err != nil {
		t.Fatalf("close FIFO writer: %v", err)
	}
	if err := <-finishErr; err == nil {
		t.Fatal("first Finish accepted the empty gated body")
	}
	if path, ok := service.stagedPath(object.ObjectID); !ok || path != replacementPath {
		t.Fatalf("failed Finish verification discarded the replacement staged body: map=%q ok=%v replacement=%q", path, ok, replacementPath)
	}
	if _, err := os.Stat(replacementPath); err != nil {
		t.Fatalf("replacement body was removed: %v", err)
	}

	// The next Finish publishes the replacement body instead of returning
	// ErrNotStaged (409 to the relay).
	if _, err := service.Finish(ctx, ref); err != nil {
		t.Fatalf("Finish after failed concurrent verification: %v", err)
	}
	finalPath := service.finalPath(object.ObjectID)
	if got, err := os.ReadFile(finalPath); err != nil || !bytes.Equal(got, body) {
		t.Fatalf("published body = %q err=%v, want %q", got, err, body)
	}
	if _, ok := service.stagedPath(object.ObjectID); ok {
		t.Fatal("published object left a staged mapping")
	}
}

// While a Finish claim is active, retries may supersede the staged body several
// times; their old paths stay on disk until the last claim releases so Finish
// can keep reading/renaming what it captured. Releasing removes exactly the
// retired paths and leaves the newest staged body finishable.
func TestRetryDuringFinishClaimDefersSupersededRemovalUntilRelease(t *testing.T) {
	ctx := context.Background()
	now := time.Unix(1_700_000_000, 0).UTC()
	body := []byte("sealed-ciphertext")
	object := objectFixture(now)
	object.Length, object.Reserved, object.Digest = int64(len(body)), int64(len(body)), digestOf(body)
	db := &fakeStore{t: t}
	db.getFn = func(context.Context, string) (store.PayloadObject, error) { return object, nil }
	db.confirmFn = func(_ context.Context, id string, length int64, digest []byte, at time.Time) (store.PayloadObject, error) {
		if id != object.ObjectID || length != object.Length || !bytes.Equal(digest, object.Digest) {
			t.Fatalf("confirm id=%s length=%d digest=%x", id, length, digest)
		}
		ready := object
		ready.State = store.PayloadReady
		ready.ReadyAt = &at
		return ready, nil
	}
	service := newTestService(t, db, testConfig(t.TempDir()), now)
	ref := Ref{ObjectID: object.ObjectID, HostID: object.HostID}

	if err := service.Write(ctx, ref, bytes.NewReader(body)); err != nil {
		t.Fatalf("initial Write: %v", err)
	}
	firstPath, ok := service.stagedPath(object.ObjectID)
	if !ok {
		t.Fatal("initial body was not staged")
	}
	claimed, ok := service.claimStaged(object.ObjectID)
	if !ok || claimed != firstPath {
		t.Fatalf("claim = %q ok=%v, want %q", claimed, ok, firstPath)
	}
	if err := service.Write(ctx, ref, bytes.NewReader(body)); err != nil {
		t.Fatalf("second Write: %v", err)
	}
	secondPath, ok := service.stagedPath(object.ObjectID)
	if !ok || secondPath == firstPath {
		t.Fatalf("second staged path = %q ok=%v", secondPath, ok)
	}
	if _, err := os.Stat(firstPath); err != nil {
		t.Fatalf("claimed path was unlinked before release: %v", err)
	}
	if err := service.Write(ctx, ref, bytes.NewReader(body)); err != nil {
		t.Fatalf("third Write: %v", err)
	}
	thirdPath, ok := service.stagedPath(object.ObjectID)
	if !ok || thirdPath == secondPath {
		t.Fatalf("third staged path = %q ok=%v", thirdPath, ok)
	}
	for _, path := range []string{firstPath, secondPath, thirdPath} {
		if _, err := os.Stat(path); err != nil {
			t.Fatalf("staged path %q disappeared while claim active: %v", path, err)
		}
	}

	service.releaseStaged(object.ObjectID)
	for _, path := range []string{firstPath, secondPath} {
		if _, err := os.Stat(path); !errors.Is(err, os.ErrNotExist) {
			t.Fatalf("retired path %q survived release: %v", path, err)
		}
	}
	if _, err := os.Stat(thirdPath); err != nil {
		t.Fatalf("current staged body was removed by release: %v", err)
	}
	if path, ok := service.stagedPath(object.ObjectID); !ok || path != thirdPath {
		t.Fatalf("staged map = %q ok=%v, want %q", path, ok, thirdPath)
	}
	if _, err := service.Finish(ctx, ref); err != nil {
		t.Fatalf("Finish after release: %v", err)
	}
}

// A successful rename commits the claimed body even when a retry installed a
// newer staged body while verification was in flight: completing the Finish
// retires the replacement mapping and its temp file instead of leaving an
// orphan behind a ready object. This mirrors the rename -> completeStaged ->
// publishCommitted sequence of Finish.
func TestCompletingSuccessfulFinishRetiresReplacementStagedBody(t *testing.T) {
	ctx := context.Background()
	now := time.Unix(1_700_000_000, 0).UTC()
	body := []byte("sealed-ciphertext")
	object := objectFixture(now)
	object.Length, object.Reserved, object.Digest = int64(len(body)), int64(len(body)), digestOf(body)
	db := &fakeStore{t: t}
	db.getFn = func(context.Context, string) (store.PayloadObject, error) { return object, nil }
	service := newTestService(t, db, testConfig(t.TempDir()), now)
	ref := Ref{ObjectID: object.ObjectID, HostID: object.HostID}

	if err := service.Write(ctx, ref, bytes.NewReader(body)); err != nil {
		t.Fatalf("initial Write: %v", err)
	}
	claimed, ok := service.claimStaged(object.ObjectID)
	if !ok {
		t.Fatal("claim failed")
	}
	// The retry installs T2 and retires T1 while the Finish claim is active.
	if err := service.Write(ctx, ref, bytes.NewReader(body)); err != nil {
		t.Fatalf("retry Write: %v", err)
	}
	replacement, ok := service.stagedPath(object.ObjectID)
	if !ok || replacement == claimed {
		t.Fatalf("replacement = %q ok=%v claimed=%q", replacement, ok, claimed)
	}

	finalPath := service.finalPath(object.ObjectID)
	if err := os.MkdirAll(filepath.Dir(finalPath), 0o750); err != nil {
		t.Fatal(err)
	}
	if err := os.Rename(claimed, finalPath); err != nil {
		t.Fatalf("rename claimed body while claim active: %v", err)
	}
	removals := service.completeStaged(object.ObjectID)
	for _, path := range removals {
		if err := os.Remove(path); err != nil && !errors.Is(err, os.ErrNotExist) {
			t.Fatalf("remove retired path: %v", err)
		}
	}
	if got, err := os.ReadFile(finalPath); err != nil || !bytes.Equal(got, body) {
		t.Fatalf("final body = %q err=%v", got, err)
	}
	if _, ok := service.stagedPath(object.ObjectID); ok {
		t.Fatal("successful completion left a staged mapping")
	}
	if _, err := os.Stat(replacement); !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("replacement temp survived successful completion: %v", err)
	}
	entries, err := os.ReadDir(service.tmp)
	if err != nil {
		t.Fatal(err)
	}
	if len(entries) != 0 {
		t.Fatalf("tmp entries after successful completion = %v", entries)
	}
}

// Cancel marks the object cancelled before discarding staged bytes. A Write
// that validated its body just before the cancel must not install that body
// after the discard; the gate in setStaged refuses it and Write cleans up its
// own temp file.
func TestCancelledObjectRefusesLateStagedInstall(t *testing.T) {
	ctx := context.Background()
	now := time.Unix(1_700_000_000, 0).UTC()
	body := []byte("sealed-ciphertext")
	object := objectFixture(now)
	object.Length, object.Reserved, object.Digest = int64(len(body)), int64(len(body)), digestOf(body)
	db := &fakeStore{t: t}
	db.getFn = func(context.Context, string) (store.PayloadObject, error) { return object, nil }
	service := newTestService(t, db, testConfig(t.TempDir()), now)
	ref := Ref{ObjectID: object.ObjectID, HostID: object.HostID}

	if err := service.Write(ctx, ref, bytes.NewReader(body)); err != nil {
		t.Fatalf("initial Write: %v", err)
	}
	// Mirror Cancel: mark cancelled, then discard the staged slot.
	service.markCancelled(object.ObjectID)
	service.discardStaged(object.ObjectID)

	err := service.Write(ctx, ref, bytes.NewReader(body))
	if !errors.Is(err, ErrExpired) {
		t.Fatalf("late Write after Cancel = %v, want ErrExpired", err)
	}
	if _, ok := service.stagedPath(object.ObjectID); ok {
		t.Fatal("cancelled object accepted a late staged install")
	}
	entries, err := os.ReadDir(service.tmp)
	if err != nil {
		t.Fatal(err)
	}
	if len(entries) != 0 {
		t.Fatalf("late Write left temp files behind: %v", entries)
	}
}

// A retry whose initial reservation read overlapped a Finish that just
// published the final file must not install its staged body behind the ready
// object. setStaged refuses once the final file exists, Write removes its own
// temp file, and no staged orphan remains.
func TestWriteDoesNotInstallStagedBodyAfterFinalIsPublished(t *testing.T) {
	ctx := context.Background()
	now := time.Unix(1_700_000_000, 0).UTC()
	body := []byte("sealed-ciphertext")
	object := objectFixture(now)
	object.Length, object.Reserved, object.Digest = int64(len(body)), int64(len(body)), digestOf(body)
	db := &fakeStore{t: t}
	// The retry's GetPayload observed the reservation before Finish committed
	// the ready row; the final file is already on disk.
	db.getFn = func(context.Context, string) (store.PayloadObject, error) { return object, nil }
	service := newTestService(t, db, testConfig(t.TempDir()), now)
	ref := Ref{ObjectID: object.ObjectID, HostID: object.HostID}
	finalPath := service.finalPath(object.ObjectID)
	mustWriteFile(t, finalPath, body)

	err := service.Write(ctx, ref, bytes.NewReader(body))
	if !errors.Is(err, ErrNotReady) {
		t.Fatalf("Write behind published final = %v, want ErrNotReady", err)
	}
	if _, ok := service.stagedPath(object.ObjectID); ok {
		t.Fatal("published object accepted a staged install")
	}
	entries, err := os.ReadDir(service.tmp)
	if err != nil {
		t.Fatal(err)
	}
	if len(entries) != 0 {
		t.Fatalf("Write behind published final left temp files: %v", entries)
	}
	if got, err := os.ReadFile(finalPath); err != nil || !bytes.Equal(got, body) {
		t.Fatalf("published final changed: %q err=%v", got, err)
	}
}
