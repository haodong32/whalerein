package payload

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"errors"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"sort"
	"strings"
	"sync"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/objectcleanup"
	"github.com/whalerein/whalerein/services/access/internal/store"
)

// Write stages the complete body on the same volume as the final object. The
// read is capped at one byte beyond the reservation, so a missing or dishonest
// length cannot cause an unbounded read or write. The temp file is removed on
// any mismatch and is never readable.
func (s *Service) Write(ctx context.Context, ref Ref, body io.Reader) error {
	if !s.Enabled() {
		return ErrDisabled
	}
	if err := validateRef(ref); err != nil {
		return err
	}
	if body == nil {
		return fmt.Errorf("%w: body is required", ErrInvalid)
	}
	object, err := s.store.GetPayload(ctx, ref.ObjectID)
	if err != nil {
		if errors.Is(err, store.ErrNotFound) {
			return ErrNotFound
		}
		return err
	}
	if !s.owns(object) {
		return ErrNotFound
	}
	if !refMatches(ref, object) {
		return ErrForbidden
	}
	now := s.now().UTC()
	if !object.ExpiresAt.After(now) {
		s.closeObject(ctx, object.ObjectID)
		return ErrExpired
	}
	if object.State != store.PayloadReserved {
		if object.State == store.PayloadExpired || object.State == store.PayloadDeleted {
			return ErrExpired
		}
		return ErrNotReady
	}
	// Each attempt stages into its own temp path. The previously staged body
	// stays intact and Finish-readable until this attempt's body is fully
	// written and validated, so a retry that aborts mid-body keeps the
	// reservation's earlier verified body instead of destroying it.
	tempPath, err := s.newStagedPath(object.ObjectID)
	if err != nil {
		return err
	}
	file, err := os.OpenFile(tempPath, os.O_WRONLY|os.O_CREATE|os.O_EXCL, 0o600)
	if err != nil {
		return fmt.Errorf("stage payload: %w", sanitizeError(err))
	}
	// The upload timeout bounds one staged write even when the caller's
	// context lives longer; a slow or stalled body is cancelled and its temp
	// file removed.
	writeCtx, cancelWrite := context.WithTimeout(ctx, s.config.UploadTimeout)
	defer cancelWrite()
	hasher := sha256.New()
	written, copyErr := io.Copy(io.MultiWriter(file, hasher), io.LimitReader(contextReader{ctx: writeCtx, reader: body}, object.Length+1))
	syncErr := file.Sync()
	closeErr := file.Close()
	if copyErr != nil {
		_ = os.Remove(tempPath)
		return fmt.Errorf("stage payload: %w", copyErr)
	}
	if syncErr != nil {
		_ = os.Remove(tempPath)
		return fmt.Errorf("stage payload: %w", sanitizeError(syncErr))
	}
	if closeErr != nil {
		_ = os.Remove(tempPath)
		return fmt.Errorf("stage payload: %w", sanitizeError(closeErr))
	}
	if written != object.Length {
		_ = os.Remove(tempPath)
		return fmt.Errorf("%w: got %d bytes, want %d", ErrLengthMismatch, written, object.Length)
	}
	if !bytes.Equal(hasher.Sum(nil), object.Digest) {
		_ = os.Remove(tempPath)
		return ErrDigestMismatch
	}
	// Swap the staged entry only after validation. The superseded body (from a
	// prior attempt) is removed only now, so concurrent duplicate PUTs leave
	// exactly one managed ciphertext copy per reservation.
	superseded, installed := s.setStaged(object.ObjectID, tempPath)
	if !installed {
		// The object was cancelled or published while this attempt was
		// uploading; do not re-install bytes after Cancel discarded the staged
		// slot or behind a committed final file.
		_ = os.Remove(tempPath)
		if _, statErr := os.Stat(s.finalPath(object.ObjectID)); statErr == nil {
			return ErrNotReady
		}
		return ErrExpired
	}
	for _, previous := range superseded {
		_ = os.Remove(previous)
	}
	return nil
}

// Finish verifies the staged body again, fsyncs it, atomically renames it onto
// the quota volume and only then commits the metadata to ready. If the metadata
// commit fails, the file remains committed on disk and reconciliation can
// publish it without exposing a partially written object.
func (s *Service) Finish(ctx context.Context, ref Ref) (Object, error) {
	if !s.Enabled() {
		return Object{}, ErrDisabled
	}
	if err := validateRef(ref); err != nil {
		return Object{}, err
	}
	object, err := s.store.GetPayload(ctx, ref.ObjectID)
	if err != nil {
		if errors.Is(err, store.ErrNotFound) {
			return Object{}, ErrNotFound
		}
		return Object{}, err
	}
	if !s.owns(object) {
		return Object{}, ErrNotFound
	}
	if !refMatches(ref, object) {
		return Object{}, ErrForbidden
	}
	now := s.now().UTC()
	if object.State == store.PayloadReady {
		if !object.ExpiresAt.After(now) {
			return Object{}, ErrExpired
		}
		// Bytes staged by a late retry are redundant once the object is ready.
		s.discardStaged(object.ObjectID)
		return object, nil
	}
	if object.State != store.PayloadReserved {
		return Object{}, ErrExpired
	}
	if !object.ExpiresAt.After(now) {
		s.closeObject(ctx, object.ObjectID)
		return Object{}, ErrExpired
	}
	// Claim the staged path for the whole verify/rename window. A concurrent
	// retry may install a newer verified body, but the path claimed here is not
	// unlinked until this Finish releases it, and a failed verification clears
	// only this exact path (never the retry's replacement).
	tempPath, staged := s.claimStaged(object.ObjectID)
	if !staged {
		// A prior Finish may have renamed the file but failed to commit the
		// metadata, or the process restarted after the rename.
		if _, statErr := os.Stat(s.finalPath(object.ObjectID)); statErr == nil {
			return s.publishCommitted(ctx, object)
		}
		return Object{}, ErrNotStaged
	}
	completed := false
	defer func() {
		if !completed {
			s.releaseStaged(object.ObjectID)
		}
	}()
	finalPath := s.finalPath(object.ObjectID)
	length, digest, err := fileDigest(tempPath)
	if err != nil {
		// A concurrent Finish for the same reservation may have renamed this
		// claimed path before this call opened it. If the committed final
		// object exists and verifies against the reservation, publication
		// already succeeded: adopt the sibling result instead of reporting a
		// raw filesystem error. The deferred releaseStaged still ends this
		// Finish's claim, so claim counts and retired paths stay balanced.
		if errors.Is(err, os.ErrNotExist) {
			if published, ok := s.publishedBySibling(ctx, object, finalPath); ok {
				return published, nil
			}
		}
		s.discardFailedStaged(object.ObjectID, tempPath)
		return Object{}, fmt.Errorf("verify staged payload: %w", sanitizeError(err))
	}
	if length != object.Length {
		s.discardFailedStaged(object.ObjectID, tempPath)
		return Object{}, fmt.Errorf("%w: got %d bytes, want %d", ErrLengthMismatch, length, object.Length)
	}
	if !bytes.Equal(digest, object.Digest) {
		s.discardFailedStaged(object.ObjectID, tempPath)
		return Object{}, ErrDigestMismatch
	}
	if err := os.MkdirAll(filepath.Dir(finalPath), 0o750); err != nil {
		return Object{}, fmt.Errorf("publish payload: %w", sanitizeError(err))
	}
	// The provider digest is part of publication: it is written atomically
	// beside the object before the object itself becomes visible. A crash
	// between the two writes leaves either an ignored sidecar or an object
	// whose digest is recomputed on the first verification.
	if err := s.writeDigestSidecar(object.ObjectID, digest); err != nil {
		return Object{}, fmt.Errorf("publish payload digest: %w", sanitizeError(err))
	}
	if err := os.Rename(tempPath, finalPath); err != nil {
		// Two Finish calls for one reservation can both claim and verify the
		// same staged path and race the rename. The winner publishes the
		// object; the loser sees the claimed temp path disappear. Recognize
		// that outcome only when the committed final object exists and matches
		// the reservation, and return the same idempotent ready result. Every
		// other rename error remains a real publish failure. This Finish's
		// claim is still released by the deferred releaseStaged.
		if errors.Is(err, os.ErrNotExist) {
			if published, ok := s.publishedBySibling(ctx, object, finalPath); ok {
				return published, nil
			}
		}
		return Object{}, fmt.Errorf("publish payload: %w", sanitizeError(err))
	}
	if err := syncDirectory(filepath.Dir(finalPath)); err != nil {
		return Object{}, fmt.Errorf("publish payload: %w", sanitizeError(err))
	}
	// The rename committed this verified body. Any mapping a concurrent retry
	// installed while verification was in flight is now superseded, so retire
	// it together with any deferred older paths.
	removals := s.completeStaged(object.ObjectID)
	completed = true
	for _, path := range removals {
		_ = os.Remove(path)
	}
	return s.publishCommitted(ctx, object)
}

// publishedBySibling recognizes a Finish that lost the staged-open or rename
// race to a concurrent Finish for the same reservation: the sibling already
// moved the shared claimed path onto finalPath and published it. It adopts that
// publication only when the committed final object exists and still hashes to
// the reservation's exact length and ciphertext digest, returning the same
// idempotent ready object. The caller keeps its in-flight claim so the deferred
// releaseStaged balances finishing[] and retires any replacement staged path;
// this helper never clears the staged map or claim state itself. A missing,
// unreadable or mismatched final object returns ok=false so the caller keeps
// its original staging/publish error.
func (s *Service) publishedBySibling(ctx context.Context, object Object, finalPath string) (Object, bool) {
	if _, err := os.Stat(finalPath); err != nil {
		return Object{}, false
	}
	length, digest, err := fileDigest(finalPath)
	if err != nil || length != object.Length || !bytes.Equal(digest, object.Digest) {
		return Object{}, false
	}
	published, err := s.publishVerifiedCommitted(ctx, object, length, digest)
	if err != nil {
		return Object{}, false
	}
	return published, true
}

func (s *Service) publishCommitted(ctx context.Context, object Object) (Object, error) {
	length, digest, err := fileDigest(s.finalPath(object.ObjectID))
	if err != nil {
		if errors.Is(err, os.ErrNotExist) {
			s.closeObject(ctx, object.ObjectID)
			return Object{}, ErrNotFound
		}
		return Object{}, fmt.Errorf("verify committed payload: %w", sanitizeError(err))
	}
	if length != object.Length || !bytes.Equal(digest, object.Digest) {
		return Object{}, ErrDigestMismatch
	}
	return s.publishVerifiedCommitted(ctx, object, length, digest)
}

func (s *Service) publishVerifiedCommitted(ctx context.Context, object Object, length int64, digest []byte) (Object, error) {
	// Reconciliation may publish a file written before digests were recorded
	// beside objects. The digest just recomputed is authoritative.
	if _, ok := readDigestSidecar(s.digestSidecarPath(object.ObjectID)); !ok {
		_ = s.writeDigestSidecar(object.ObjectID, digest)
	}
	ready, err := s.store.ConfirmPayloadReady(ctx, object.ObjectID, length, digest, s.now().UTC())
	if err != nil {
		if !errors.Is(err, store.ErrNotFound) {
			return Object{}, err
		}
		// A concurrent Finish retry or Recover pass can publish the exact file
		// before this confirmation runs. That is an idempotent success, not an
		// expiry fence: the ready row must still be unexpired and match the
		// committed file. Every other reload outcome keeps the previous
		// fail-closed expiry result so cleanup owns the bytes.
		current, loadErr := s.store.GetPayload(ctx, object.ObjectID)
		if loadErr == nil && current.State == store.PayloadReady {
			if !current.ExpiresAt.After(s.now().UTC()) {
				return Object{}, ErrExpired
			}
			if current.Length == length && bytes.Equal(current.Digest, digest) {
				s.observe(ctx)
				return current, nil
			}
			return Object{}, ErrDigestMismatch
		}
		return Object{}, ErrExpired
	}
	s.observe(ctx)
	return ready, nil
}

// Stat reports the exact committed length and recorded ciphertext digest of one
// ready object without opening a reader or taking a lease. A missing file is a
// non-destructive miss: the caller decides whether the metadata row should be
// invalidated. An object written before content digests were recorded is
// stream-hashed exactly once and gains a sidecar so repeated verification does
// not pay for a full read.
func (s *Service) Stat(ctx context.Context, ref Ref) (StatResult, error) {
	if !s.Enabled() {
		return StatResult{}, ErrDisabled
	}
	if err := validateRef(ref); err != nil {
		return StatResult{}, err
	}
	object, err := s.store.GetPayload(ctx, ref.ObjectID)
	if err != nil {
		if errors.Is(err, store.ErrNotFound) {
			return StatResult{}, ErrNotFound
		}
		return StatResult{}, err
	}
	if !s.owns(object) {
		return StatResult{}, ErrNotFound
	}
	if !refMatches(ref, object) {
		return StatResult{}, ErrForbidden
	}
	if object.State != store.PayloadReady || !object.ExpiresAt.After(s.now().UTC()) {
		return StatResult{}, nil
	}
	info, err := os.Stat(s.finalPath(object.ObjectID))
	if err != nil {
		if errors.Is(err, os.ErrNotExist) {
			return StatResult{}, nil
		}
		return StatResult{}, fmt.Errorf("verify payload: %w", sanitizeError(err))
	}
	digest, err := s.objectDigest(object)
	if err != nil {
		return StatResult{}, fmt.Errorf("verify payload digest: %w", sanitizeError(err))
	}
	return StatResult{Length: info.Size(), Found: true, SHA256: digest}, nil
}

// digestSidecarPath names the provider-digest sidecar for one committed object.
// The .sha256 suffix is deliberately outside every managed filename pattern:
// reconciliation compares objects, never sidecars.
func (s *Service) digestSidecarPath(objectID string) string {
	return s.finalPath(objectID) + ".sha256"
}

// objectDigest returns the recorded digest of one committed object. A missing
// or unreadable sidecar is regenerated by streaming the file once; a hash
// failure is returned so verification fails closed instead of answering from a
// partial read.
func (s *Service) objectDigest(object Object) ([]byte, error) {
	sidecar := s.digestSidecarPath(object.ObjectID)
	if digest, ok := readDigestSidecar(sidecar); ok {
		return digest, nil
	}
	length, digest, err := fileDigest(s.finalPath(object.ObjectID))
	if err != nil {
		return nil, err
	}
	if length != object.Length {
		return nil, fmt.Errorf("%w: got %d bytes, want %d", ErrLengthMismatch, length, object.Length)
	}
	if err := s.writeDigestSidecar(object.ObjectID, digest); err != nil {
		// The freshly computed digest is authoritative for this call; the
		// sidecar only saves a future read, so its failure is not a match.
		if s.logger != nil {
			s.logger.Warn("payload digest sidecar write failed", "error", sanitizeError(err).Error())
		}
	}
	return digest, nil
}

// writeDigestSidecar atomically records one lowercase hex SHA-256 beside the
// object. A temporary name that no scanner matches keeps a crash mid-write from
// being read as a digest.
func (s *Service) writeDigestSidecar(objectID string, digest []byte) error {
	if len(digest) != sha256.Size {
		return ErrDigestMismatch
	}
	path := s.digestSidecarPath(objectID)
	directory := filepath.Dir(path)
	if err := os.MkdirAll(directory, 0o750); err != nil {
		return err
	}
	file, err := os.CreateTemp(directory, "."+objectID+".sha256-*")
	if err != nil {
		return err
	}
	temp := file.Name()
	defer func() {
		if temp != "" {
			_ = os.Remove(temp)
		}
	}()
	if _, err := file.WriteString(hex.EncodeToString(digest) + "\n"); err != nil {
		_ = file.Close()
		return err
	}
	if err := file.Sync(); err != nil {
		_ = file.Close()
		return err
	}
	if err := file.Close(); err != nil {
		return err
	}
	if err := os.Rename(temp, path); err != nil {
		return err
	}
	temp = ""
	return syncDirectory(directory)
}

// readDigestSidecar decodes one sidecar. Any unreadable or malformed content is
// reported absent so the caller recomputes instead of trusting unknown bytes.
func readDigestSidecar(path string) ([]byte, bool) {
	raw, err := os.ReadFile(path)
	if err != nil {
		return nil, false
	}
	digest, err := hex.DecodeString(strings.TrimSpace(string(raw)))
	if err != nil || len(digest) != sha256.Size {
		return nil, false
	}
	return digest, true
}

// Open returns a lease-backed reader for one ready object. The lease is
// released exactly once on Close, so a retry or double close cannot
// double-release the charge.
func (s *Service) Open(ctx context.Context, ref Ref) (io.ReadCloser, Object, error) {
	if !s.Enabled() {
		return nil, Object{}, ErrDisabled
	}
	if err := validateRef(ref); err != nil {
		return nil, Object{}, err
	}
	now := s.now().UTC()
	current, err := s.store.GetPayload(ctx, ref.ObjectID)
	if err != nil {
		if errors.Is(err, store.ErrNotFound) {
			return nil, Object{}, ErrNotFound
		}
		return nil, Object{}, err
	}
	if !s.owns(current) {
		return nil, Object{}, ErrNotFound
	}
	if !refMatches(ref, current) {
		return nil, Object{}, ErrForbidden
	}
	if current.ReaderCount >= MaxReadersPerObject {
		return nil, Object{}, fmt.Errorf("%w: too many readers", ErrCapacity)
	}
	leaseID, err := randomID()
	if err != nil {
		return nil, Object{}, err
	}
	object, err := s.store.OpenPayloadRead(ctx, s.readScope(ref), leaseID, now)
	if err != nil {
		switch {
		case errors.Is(err, store.ErrPayloadScopeMismatch):
			return nil, Object{}, ErrForbidden
		case errors.Is(err, store.ErrPayloadReaderLimit):
			return nil, Object{}, fmt.Errorf("%w: too many readers", ErrCapacity)
		case errors.Is(err, store.ErrNotFound):
			return nil, Object{}, s.classifyUnavailable(ctx, ref.ObjectID, now)
		default:
			return nil, Object{}, err
		}
	}
	file, err := os.Open(s.finalPath(object.ObjectID))
	if err != nil {
		// A shared metadata row can outlive another node's file. Missing local
		// bytes are a non-destructive miss: release only this reader's lease
		// and let the owning node's recovery fence its own row.
		s.releaseLease(object.ObjectID, leaseID)
		return nil, Object{}, ErrNotFound
	}
	info, err := file.Stat()
	if err != nil || info.Size() != object.Length {
		_ = file.Close()
		s.releaseLease(object.ObjectID, leaseID)
		return nil, Object{}, ErrNotFound
	}
	reader := &leaseReader{
		File:      file,
		deadline:  time.Now().Add(s.config.ReadTimeout),
		expiresAt: object.ExpiresAt,
		now:       s.now,
		cancelled: func() bool { return s.isCancelled(object.ObjectID) },
	}
	reader.release = func() { s.releaseLease(object.ObjectID, leaseID) }
	return reader, object, nil
}

func (s *Service) classifyUnavailable(ctx context.Context, objectID string, now time.Time) error {
	object, err := s.store.GetPayload(ctx, objectID)
	if err != nil {
		if errors.Is(err, store.ErrNotFound) {
			return ErrNotFound
		}
		return err
	}
	switch object.State {
	case store.PayloadExpired, store.PayloadDeleted:
		return ErrExpired
	case store.PayloadReserved:
		return ErrNotReady
	default:
		if !object.ExpiresAt.After(now) {
			return ErrExpired
		}
		return ErrNotFound
	}
}

// Recover repairs the quota directory and metadata after restart in bounded
// batches: elapsed objects close, stale reservations publish a verified
// committed file or are abandoned, missing files fence ready rows, and files
// without live metadata are removed.
func (s *Service) Recover(ctx context.Context) error {
	if !s.Enabled() {
		return nil
	}
	now := s.now().UTC()
	batch := s.config.CleanupBatch
	var errs []error
	ownerID := s.ownerID()
	expired, err := s.store.ExpirePayloads(ctx, store.PayloadCleanupScope{Backend: store.ObjectBackendHTTP, OwnerID: ownerID}, now, batch)
	if err != nil {
		errs = append(errs, err)
	}
	repairs := len(expired)
	stale, err := s.store.StaleReservedPayloads(ctx, store.PayloadCleanupScope{Backend: store.ObjectBackendHTTP, OwnerID: ownerID}, now.Add(-s.config.UploadTimeout), batch)
	if err != nil {
		errs = append(errs, err)
	}
	for _, object := range stale {
		if !s.owns(object) {
			continue
		}
		if _, statErr := os.Stat(s.finalPath(object.ObjectID)); statErr == nil {
			if _, publishErr := s.publishCommitted(ctx, object); publishErr == nil {
				repairs++
				continue
			}
		}
		if _, cancelErr := s.store.CancelPayload(ctx, store.PayloadReadScope{ObjectID: object.ObjectID, OwnerID: ownerID}, now); cancelErr != nil {
			errs = append(errs, cancelErr)
		} else {
			repairs++
		}
	}
	// Every pass pages through all ready rows so a missing-file row with a high
	// object id is reached even when the first page is full of healthy rows.
	afterID := ""
	for {
		page, pageErr := s.store.ReadyPayloadPage(ctx, ownerID, afterID, batch)
		if pageErr != nil {
			errs = append(errs, pageErr)
			break
		}
		if len(page) == 0 {
			break
		}
		for _, object := range page {
			if !s.owns(object) {
				continue
			}
			if _, statErr := os.Stat(s.finalPath(object.ObjectID)); errors.Is(statErr, os.ErrNotExist) {
				if _, cancelErr := s.store.CancelPayload(ctx, store.PayloadReadScope{ObjectID: object.ObjectID, OwnerID: ownerID}, now); cancelErr != nil {
					errs = append(errs, cancelErr)
				} else {
					repairs++
				}
			}
		}
		lastID := page[len(page)-1].ObjectID
		if lastID <= afterID {
			// Defensive stop for a store that does not advance the cursor.
			break
		}
		afterID = lastID
		if len(page) < batch {
			break
		}
	}
	// The managed-file directory has no durable cursor, so scan it in bounded
	// pages until the lexicographic end. Repeated calls would otherwise revisit
	// the same lowest-id files forever and never reach a high-id orphan.
	scanCursor := managedScanCursor{}
	orphans := 0
	for {
		files, nextCursor, done, scanErr := s.scanManagedFilesPage(scanCursor, batch*4)
		if scanErr != nil {
			errs = append(errs, scanErr)
			break
		}
		for _, file := range files {
			object, getErr := s.store.GetPayload(ctx, file.ObjectID)
			switch {
			case errors.Is(getErr, store.ErrNotFound):
				if removeErr := removeCommittedFiles(file.Path); removeErr != nil {
					errs = append(errs, removeErr)
					continue
				}
				orphans++
			case getErr != nil:
				errs = append(errs, getErr)
			case !s.owns(object):
				// Another node's metadata must not cause this node to delete a
				// file from its own root.
				continue
			case object.State == store.PayloadDeleted:
				if removeErr := removeCommittedFiles(file.Path); removeErr != nil {
					errs = append(errs, removeErr)
					continue
				}
				orphans++
			}
		}
		if done || nextCursor == scanCursor {
			break
		}
		scanCursor = nextCursor
	}
	if s.metrics != nil {
		s.metrics.PayloadReconcile("repairs", repairs)
		s.metrics.PayloadReconcile("orphans", orphans)
	}
	s.observe(ctx)
	if s.logger != nil && (repairs > 0 || orphans > 0) {
		s.logger.Info("payload storage reconciled", "repairs", repairs, "orphans", orphans)
	}
	return errors.Join(errs...)
}

// managedScanCursor is the lexicographic continuation for one bounded pass over
// the managed ciphertext directory. Phase zero walks staged temp files; phase
// one walks committed object files in subdirectory order. The zero cursor
// starts a full scan. Both phases are ordered by object id so every pass makes
// forward progress and high-id files are eventually reached.
type managedScanCursor struct {
	phase int
	dir   string
	after string
}

// scanManagedFilesPage returns at most limit managed files strictly after the
// cursor. It keeps the per-call memory bounded while still exposing a
// continuation for the remaining files. A nil error with done=true means the
// lexicographic end was reached.
func (s *Service) scanManagedFilesPage(cursor managedScanCursor, limit int) ([]managedFile, managedScanCursor, bool, error) {
	if limit <= 0 {
		return nil, cursor, true, nil
	}
	files := make([]managedFile, 0, limit)
	position := cursor
	objectDir, objectAfter := "", ""
	if cursor.phase == 0 {
		entries, err := os.ReadDir(s.tmp)
		if err != nil && !errors.Is(err, os.ErrNotExist) {
			return nil, cursor, false, err
		}
		if err == nil {
			sort.Slice(entries, func(i, j int) bool { return entries[i].Name() < entries[j].Name() })
			for _, entry := range entries {
				if entry.IsDir() || entry.Name() <= cursor.after {
					continue
				}
				id, ok := matchTemporaryName(entry.Name())
				if !ok {
					continue
				}
				if len(files) >= limit {
					return files, position, false, nil
				}
				files = append(files, managedFile{ObjectID: id, Path: filepath.Join(s.tmp, entry.Name())})
				position = managedScanCursor{phase: 0, after: entry.Name()}
			}
		}
	} else {
		objectDir, objectAfter = cursor.dir, cursor.after
	}
	subdirs, err := os.ReadDir(s.objects)
	if err != nil {
		if errors.Is(err, os.ErrNotExist) {
			return files, position, true, nil
		}
		return nil, cursor, false, err
	}
	sort.Slice(subdirs, func(i, j int) bool { return subdirs[i].Name() < subdirs[j].Name() })
	for _, sub := range subdirs {
		if !sub.IsDir() || sub.Name() < objectDir {
			continue
		}
		after := ""
		if sub.Name() == objectDir {
			after = objectAfter
		}
		entries, err := os.ReadDir(filepath.Join(s.objects, sub.Name()))
		if err != nil {
			return nil, cursor, false, err
		}
		sort.Slice(entries, func(i, j int) bool { return entries[i].Name() < entries[j].Name() })
		for _, entry := range entries {
			if entry.IsDir() || entry.Name() <= after {
				continue
			}
			id, ok := matchObjectName(entry.Name())
			if !ok {
				continue
			}
			if len(files) >= limit {
				return files, position, false, nil
			}
			files = append(files, managedFile{ObjectID: id, Path: filepath.Join(s.objects, sub.Name(), entry.Name())})
			position = managedScanCursor{phase: 1, dir: sub.Name(), after: entry.Name()}
		}
	}
	return files, position, true, nil
}

// Cleanup expires elapsed objects, deletes files with no active reader,
// releases capacity once, and retries failed deletions with a bounded backoff.
// The shared objectcleanup pass owns the quota and lease semantics; this method
// supplies only the local-file backend hook and the operator metrics.
func (s *Service) Cleanup(ctx context.Context) (CleanupResult, error) {
	result := CleanupResult{}
	if !s.Enabled() {
		return result, ErrDisabled
	}
	ownerID := s.ownerID()
	scope := store.PayloadCleanupScope{Backend: store.ObjectBackendHTTP, OwnerID: ownerID}
	sweep, err := objectcleanup.Sweep(ctx, objectcleanup.Steps{
		Batch:     s.config.CleanupBatch,
		Lease:     s.cleanupLease(),
		Retention: s.config.Retention,
		Now:       s.now,
		PruneLeases: func(ctx context.Context, before time.Time, limit int) (int64, error) {
			return s.store.PruneStalePayloadReaderLeases(ctx, before, limit)
		},
		Expire: func(ctx context.Context, now time.Time, limit int) ([]store.PayloadObject, error) {
			return s.store.ExpirePayloads(ctx, scope, now, limit)
		},
		Claim: func(ctx context.Context, now time.Time, limit int, lease time.Duration) ([]store.PayloadObject, error) {
			return s.store.ClaimPayloadCleanup(ctx, scope, now, limit, lease)
		},
		Delete: func(_ context.Context, object store.PayloadObject) error {
			return s.removeObjectFiles(object.ObjectID)
		},
		MarkFailure: func(ctx context.Context, object store.PayloadObject, now time.Time) error {
			return s.store.MarkPayloadCleanupFailure(ctx, object.ObjectID, now, s.cleanupRetry(object.CleanupTries))
		},
		MarkDeleted: func(ctx context.Context, objectID string, now time.Time) (bool, error) {
			return s.store.MarkPayloadDeleted(ctx, objectID, now)
		},
		Tombstones: func(ctx context.Context, before time.Time, limit int) (int64, error) {
			return s.store.DeletePayloadTombstones(ctx, scope, before, limit)
		},
		Keep: s.owns,
	})
	result.Expired = sweep.Expired
	result.Deleted = sweep.Deleted
	result.Failed = sweep.Failed
	result.ReclaimedBytes = sweep.ReclaimedBytes
	result.Tombstones = sweep.Tombstones
	if s.metrics != nil {
		s.metrics.PayloadCleanup(result.Deleted, result.ReclaimedBytes, result.Failed)
	}
	s.observe(ctx)
	if s.logger != nil && (result.Expired > 0 || result.Deleted > 0 || result.Failed > 0) {
		s.logger.Info("payload cleanup pass",
			"expired", result.Expired,
			"deleted", result.Deleted,
			"reclaimed_bytes", result.ReclaimedBytes,
			"failed", result.Failed)
	}
	return result, err
}

func (s *Service) cleanupLease() time.Duration {
	return 2 * s.config.CleanupInterval
}

func (s *Service) cleanupRetry(attempts int) time.Duration {
	retry := s.config.CleanupInterval
	for i := 0; i < attempts && retry < s.config.Retention; i++ {
		retry *= 2
	}
	if retry > s.config.Retention {
		retry = s.config.Retention
	}
	return retry
}

// removeObjectFiles deletes the committed file and any staged temp files for
// one object. A missing file is success; any other filesystem error keeps the
// charge in place for a retry.
func (s *Service) removeObjectFiles(objectID string) error {
	s.discardStaged(objectID)
	defer s.clearCancelled(objectID)
	finalPath := s.finalPath(objectID)
	if err := os.Remove(finalPath); err != nil && !errors.Is(err, os.ErrNotExist) {
		return sanitizeError(err)
	}
	if err := os.Remove(s.digestSidecarPath(objectID)); err != nil && !errors.Is(err, os.ErrNotExist) {
		return sanitizeError(err)
	}
	entries, err := os.ReadDir(s.tmp)
	if err != nil {
		if errors.Is(err, os.ErrNotExist) {
			return nil
		}
		return sanitizeError(err)
	}
	prefix := objectID + "."
	for _, entry := range entries {
		if entry.IsDir() || !strings.HasPrefix(entry.Name(), prefix) {
			continue
		}
		if _, ok := matchTemporaryName(entry.Name()); !ok {
			continue
		}
		if err := os.Remove(filepath.Join(s.tmp, entry.Name())); err != nil && !errors.Is(err, os.ErrNotExist) {
			return sanitizeError(err)
		}
	}
	return nil
}

// removeCommittedFiles deletes one committed object and its digest sidecar.
// A missing file is success; any other error is returned sanitized so a caller
// can retry without leaking a path.
func removeCommittedFiles(finalPath string) error {
	if err := os.Remove(finalPath); err != nil && !errors.Is(err, os.ErrNotExist) {
		return sanitizeError(err)
	}
	if err := os.Remove(finalPath + ".sha256"); err != nil && !errors.Is(err, os.ErrNotExist) {
		return sanitizeError(err)
	}
	return nil
}

func (s *Service) closeObject(ctx context.Context, objectID string) {
	if _, err := s.store.CancelPayload(ctx, store.PayloadReadScope{ObjectID: objectID, OwnerID: s.ownerID()}, s.now().UTC()); err != nil {
		s.logger.Warn("payload close failed", "error", sanitizeError(err).Error())
	}
	s.discardStaged(objectID)
}

func (s *Service) releaseLease(objectID, leaseID string) {
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	if err := s.store.ReleasePayloadRead(ctx, objectID, leaseID); err != nil {
		s.logger.Warn("payload reader lease release failed", "error", sanitizeError(err).Error())
	}
}

// refMatches compares the authorized scope with one stored object. An empty
// expected field is not checked. An empty *stored* AppSession is also treated
// as unbound: Host-originated uploads do not know the Access-managed session,
// so they are bound by Host, Device, channel, grant and the sealed channel
// instead. A session-bound reader of the same Device may locate such an object
// but still cannot decrypt ciphertext sealed to another Noise channel.
func refMatches(ref Ref, object Object) bool {
	checks := []struct{ expected, actual string }{
		{ref.HostID, object.HostID},
		{ref.DeviceID, object.DeviceID},
		{ref.AppSession, object.AppSession},
		{ref.ChannelID, object.ChannelID},
		{ref.Purpose, object.Purpose},
	}
	for _, check := range checks {
		if check.expected != "" && check.actual != "" && check.expected != check.actual {
			return false
		}
	}
	return true
}

func fileDigest(path string) (int64, []byte, error) {
	file, err := os.Open(path)
	if err != nil {
		return 0, nil, err
	}
	defer func() { _ = file.Close() }()
	hasher := sha256.New()
	length, err := io.Copy(hasher, file)
	if err != nil {
		return 0, nil, err
	}
	return length, hasher.Sum(nil), nil
}

func syncDirectory(path string) error {
	dir, err := os.Open(path)
	if err != nil {
		return err
	}
	defer func() { _ = dir.Close() }()
	return dir.Sync()
}

type leaseReader struct {
	*os.File
	deadline  time.Time
	expiresAt time.Time
	now       func() time.Time
	cancelled func() bool
	once      sync.Once
	release   func()
}

// Read enforces the configured read budget, the object's fixed expiry and any
// cancellation of its admission. An already-open reader therefore stops near
// the expiry or revocation instead of serving its whole lease.
func (r *leaseReader) Read(buffer []byte) (int, error) {
	if !r.deadline.IsZero() && time.Now().After(r.deadline) {
		return 0, os.ErrDeadlineExceeded
	}
	if !r.expiresAt.IsZero() && r.now != nil && !r.now().Before(r.expiresAt) {
		return 0, os.ErrDeadlineExceeded
	}
	if r.cancelled != nil && r.cancelled() {
		return 0, os.ErrDeadlineExceeded
	}
	return r.File.Read(buffer)
}

func (r *leaseReader) Close() error {
	err := r.File.Close()
	r.once.Do(func() {
		if r.release != nil {
			r.release()
		}
	})
	return err
}

type contextReader struct {
	ctx    context.Context
	reader io.Reader
}

func (r contextReader) Read(buffer []byte) (int, error) {
	select {
	case <-r.ctx.Done():
		return 0, r.ctx.Err()
	default:
	}
	return r.reader.Read(buffer)
}
