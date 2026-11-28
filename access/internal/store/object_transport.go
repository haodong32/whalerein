package store

import (
	"context"
	"errors"
	"fmt"

	"github.com/jackc/pgx/v5"
)

// Deployment-fixed object transport names. They match the configuration and
// the `backend` column of every temporary ciphertext row.
const (
	ObjectBackendHTTP = "access-http"
	ObjectBackendS3   = "s3"
)

// ErrObjectBackendMismatch reports a requested backend change while durable
// object state from another backend still exists. The operator must drain or
// expire those objects and restart before switching.
var ErrObjectBackendMismatch = errors.New("object transport backend cannot change with retained objects")

// ObjectTransportBinding is the persisted backend binding of this node.
type ObjectTransportBinding struct {
	Backend     string
	Destination string
	Found       bool
}

// ObjectTransport returns the persisted backend and destination binding. An
// absent binding is not an error: a fresh node adopts the configured values
// through BindObjectTransport.
func (s *Store) ObjectTransport(ctx context.Context) (ObjectTransportBinding, error) {
	var backend, destination string
	err := s.poolQueryRow(ctx,
		`SELECT value FROM app_settings WHERE key = 'object.backend'`).Scan(&backend)
	if err != nil {
		if errors.Is(err, pgx.ErrNoRows) {
			return ObjectTransportBinding{}, nil
		}
		return ObjectTransportBinding{}, fmt.Errorf("read object backend: %w", err)
	}
	err = s.poolQueryRow(ctx,
		`SELECT value FROM app_settings WHERE key = 'object.destination'`).Scan(&destination)
	if err != nil && !errors.Is(err, pgx.ErrNoRows) {
		return ObjectTransportBinding{}, fmt.Errorf("read object destination: %w", err)
	}
	return ObjectTransportBinding{Backend: backend, Destination: destination, Found: true}, nil
}

// BindObjectTransport persists the configured backend binding. It refuses a
// change while any reserved, ready or pending-cleanup row exists, so a node
// cannot silently reinterpret one backend's objects under another. The check
// and the write happen in one transaction.
func (s *Store) BindObjectTransport(ctx context.Context, backend, destination string) error {
	if backend != ObjectBackendHTTP && backend != ObjectBackendS3 {
		return fmt.Errorf("object backend %q is not supported", backend)
	}
	tx, err := s.poolBegin(ctx)
	if err != nil {
		return err
	}
	defer func() { _ = tx.Rollback(ctx) }()
	var retained int64
	if err := tx.QueryRow(ctx,
		`SELECT COUNT(*) FROM temporary_ciphertext_objects WHERE state <> 'deleted'`).Scan(&retained); err != nil {
		return fmt.Errorf("count retained objects: %w", err)
	}
	var current, currentDestination string
	err = tx.QueryRow(ctx,
		`SELECT value FROM app_settings WHERE key = 'object.backend'`).Scan(&current)
	switch {
	case err != nil && !errors.Is(err, pgx.ErrNoRows):
		return fmt.Errorf("read object backend: %w", err)
	case err == nil && current != backend && retained > 0:
		return fmt.Errorf("%w: %d retained objects", ErrObjectBackendMismatch, retained)
	}
	// The destination is part of the binding: switching a bucket or endpoint
	// while an S3 attempt is live would orphan that multipart upload.
	if err == nil && current == ObjectBackendS3 {
		_ = tx.QueryRow(ctx,
			`SELECT value FROM app_settings WHERE key = 'object.destination'`).Scan(&currentDestination)
		if currentDestination != destination && retained > 0 {
			return fmt.Errorf("%w: retained S3 destination", ErrObjectBackendMismatch)
		}
	}
	if _, err := tx.Exec(ctx,
		`INSERT INTO app_settings(key,value) VALUES ('object.backend',$1)
		 ON CONFLICT(key) DO UPDATE SET value = excluded.value`, backend); err != nil {
		return fmt.Errorf("write object backend: %w", err)
	}
	if _, err := tx.Exec(ctx,
		`INSERT INTO app_settings(key,value) VALUES ('object.destination',$1)
		 ON CONFLICT(key) DO UPDATE SET value = excluded.value`, destination); err != nil {
		return fmt.Errorf("write object destination: %w", err)
	}
	if err := tx.Commit(ctx); err != nil {
		return fmt.Errorf("commit object backend: %w", err)
	}
	return nil
}
