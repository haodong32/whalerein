package store

import (
	"context"
	"crypto/sha256"
	"errors"
	"strings"
	"testing"
	"time"

	"github.com/jackc/pgx/v5"
	"github.com/jackc/pgx/v5/pgconn"
	"github.com/whalerein/whalerein/services/access/pkg/identity"
)

// standaloneEnrollmentErrorFixture builds one fully valid Host enrollment so a
// failure test can invalidate exactly one field.
func standaloneEnrollmentErrorFixture() StandaloneHostEnrollment {
	return StandaloneHostEnrollment{
		HostID:              "host-standalone",
		Fingerprint:         "fingerprint-standalone",
		DisplayName:         "Studio Mac",
		OSFamily:            "macos",
		HybridPublicKey:     make([]byte, identity.PublicKeySize),
		RelayCredentialHash: make([]byte, sha256.Size),
		At:                  time.Unix(1_700_000_000, 0).UTC(),
	}
}

// standaloneTokenErrorRow scripts the seven-column enrollment-token row the
// redemption statement returns.
func standaloneTokenErrorRow(tokenID string, hash []byte, at time.Time) pgx.Row {
	return externalRow{values: []any{tokenID, hash, 1, 1, at.Add(time.Minute), at, (*time.Time)(nil)}}
}

// TestStandaloneEnrollmentRejectsInvalidFieldsBeforeSpendingTheCode proves the
// validation order: a rejected mint or submission returns a typed field error
// without opening a transaction, so an operator code is never spent on input
// the store already knows it must refuse. The scripted databases below
// deliberately install no hooks, so any storage access would be reported.
func TestStandaloneEnrollmentRejectsInvalidFieldsBeforeSpendingTheCode(t *testing.T) {
	ctx := context.Background()
	now := time.Unix(1_700_000_000, 0).UTC()
	hash := sha256.Sum256([]byte("standalone-code"))

	t.Run("token uses must be positive", func(t *testing.T) {
		if _, err := newStore(&fakeDB{t: t}).CreateStandaloneEnrollmentToken(ctx, "token-1", hash[:], 0, now.Add(time.Minute), now); err == nil || !strings.Contains(err.Error(), "max uses must be positive") {
			t.Fatalf("zero-use token error = %v", err)
		}
	})

	t.Run("hybrid key size is validated before the transaction", func(t *testing.T) {
		enrollment := standaloneEnrollmentErrorFixture()
		enrollment.HybridPublicKey = enrollment.HybridPublicKey[:identity.PublicKeySize-1]
		_, err := newStore(&fakeDB{t: t}).RedeemStandaloneEnrollmentTokenAndEnrollHost(ctx, hash[:], now, enrollment)
		if err == nil || !strings.Contains(err.Error(), "hybrid public key") {
			t.Fatalf("short hybrid key error = %v", err)
		}
	})
}

// TestCreateStandaloneEnrollmentTokenReportsConflictAndLoadFailure covers the
// durability contract around minting: an insert that affected no row is a
// conflict, and a created token that cannot be read back is a storage failure,
// not a silently zero-valued token.
func TestCreateStandaloneEnrollmentTokenReportsConflictAndLoadFailure(t *testing.T) {
	ctx := context.Background()
	now := time.Unix(1_700_000_000, 0).UTC()
	hash := sha256.Sum256([]byte("standalone-code"))

	t.Run("no affected row is a conflict", func(t *testing.T) {
		db := &fakeDB{t: t, execFn: func(context.Context, string, ...any) (pgconn.CommandTag, error) {
			return pgconn.NewCommandTag("INSERT 0 0"), nil
		}}
		if _, err := newStore(db).CreateStandaloneEnrollmentToken(ctx, "token-1", hash[:], 1, now.Add(time.Minute), now); !errors.Is(err, ErrConflict) {
			t.Fatalf("unrecorded token insert = %v, want ErrConflict", err)
		}
	})

	t.Run("created token load failure is surfaced", func(t *testing.T) {
		boom := errors.New("token read failed")
		db := &fakeDB{t: t,
			execFn: func(context.Context, string, ...any) (pgconn.CommandTag, error) {
				return pgconn.NewCommandTag("INSERT 0 1"), nil
			},
			queryRowFn: func(context.Context, string, ...any) pgx.Row { return externalRow{err: boom} },
		}
		if _, err := newStore(db).CreateStandaloneEnrollmentToken(ctx, "token-1", hash[:], 1, now.Add(time.Minute), now); !errors.Is(err, boom) {
			t.Fatalf("token load failure = %v", err)
		}
	})
}

// TestRedeemStandaloneEnrollmentTokenClassifiesStatesAndStorageFailures pins
// the fail-closed classification inside the redemption transaction: a short
// digest is invalid before any statement, a zero timestamp becomes the current
// clock, and a storage fault is surfaced instead of being reported as one of
// the terminal token states the HTTP layer maps to 401/409/410.
func TestRedeemStandaloneEnrollmentTokenClassifiesStatesAndStorageFailures(t *testing.T) {
	ctx := context.Background()
	hash := sha256.Sum256([]byte("standalone-code"))
	now := time.Unix(1_700_000_000, 0).UTC()

	t.Run("short digest is invalid before storage", func(t *testing.T) {
		if _, err := redeemStandaloneEnrollmentToken(ctx, &externalTx{}, []byte{1}, now); !errors.Is(err, ErrStandaloneTokenInvalid) {
			t.Fatalf("short digest = %v, want token invalid", err)
		}
	})

	t.Run("zero time defaults to the current clock", func(t *testing.T) {
		var recordedAt int64
		tx := &externalTx{queryRowFn: func(_ context.Context, _ string, args ...any) pgx.Row {
			recordedAt, _ = args[1].(int64)
			return standaloneTokenErrorRow("token-1", hash[:], now)
		}}
		token, err := redeemStandaloneEnrollmentToken(ctx, tx, hash[:], time.Time{})
		if err != nil || token.TokenID != "token-1" {
			t.Fatalf("token = %+v err=%v", token, err)
		}
		if recordedAt <= 0 || time.Since(time.UnixMilli(recordedAt)) > time.Minute {
			t.Fatalf("redemption time = %d, want the current clock", recordedAt)
		}
	})

	t.Run("update failure is surfaced", func(t *testing.T) {
		boom := errors.New("update failed")
		tx := &externalTx{queryRowFn: func(context.Context, string, ...any) pgx.Row { return externalRow{err: boom} }}
		_, err := redeemStandaloneEnrollmentToken(ctx, tx, hash[:], now)
		if !errors.Is(err, boom) || !strings.Contains(err.Error(), "redeem standalone enrollment token") {
			t.Fatalf("update failure = %v", err)
		}
	})

	t.Run("classification read failure is surfaced", func(t *testing.T) {
		boom := errors.New("classification read failed")
		calls := 0
		tx := &externalTx{queryRowFn: func(context.Context, string, ...any) pgx.Row {
			calls++
			if calls == 1 {
				return externalRow{err: pgx.ErrNoRows}
			}
			return externalRow{err: boom}
		}}
		if _, err := redeemStandaloneEnrollmentToken(ctx, tx, hash[:], now); !errors.Is(err, boom) {
			t.Fatalf("classification failure = %v", err)
		}
	})
}

// TestRedeemAndEnrollSurfacesTransactionAndHostWriteFailures proves a storage
// failure at any point of the combined enrollment is reported to the caller and
// the token use is not committed, so the Hub can retry the same submission.
func TestRedeemAndEnrollSurfacesTransactionAndHostWriteFailures(t *testing.T) {
	ctx := context.Background()
	hash := sha256.Sum256([]byte("standalone-code"))
	now := time.Unix(1_700_000_000, 0).UTC()
	enrollment := standaloneEnrollmentErrorFixture()

	t.Run("begin failure", func(t *testing.T) {
		db := &fakeDB{t: t, beginFn: func(context.Context) (pgx.Tx, error) { return nil, errors.New("no connection") }}
		_, err := newStore(db).RedeemStandaloneEnrollmentTokenAndEnrollHost(ctx, hash[:], now, enrollment)
		if err == nil || !strings.Contains(err.Error(), "begin standalone enrollment") {
			t.Fatalf("begin failure = %v", err)
		}
	})

	t.Run("commit failure keeps the token use uncommitted", func(t *testing.T) {
		tx := &externalTx{
			queryRowFn: func(context.Context, string, ...any) pgx.Row { return standaloneTokenErrorRow("token-1", hash[:], now) },
			execFn: func(context.Context, string, ...any) (pgconn.CommandTag, error) {
				return pgconn.NewCommandTag("UPDATE 1"), nil
			},
			commitErr: errors.New("commit failed"),
		}
		db := &fakeDB{t: t, beginFn: func(context.Context) (pgx.Tx, error) { return tx, nil }}
		_, err := newStore(db).RedeemStandaloneEnrollmentTokenAndEnrollHost(ctx, hash[:], now, enrollment)
		if err == nil || !strings.Contains(err.Error(), "commit standalone enrollment") || tx.committed {
			t.Fatalf("commit failure = %v committed=%v", err, tx.committed)
		}
	})

	t.Run("rotated grant revocation failure", func(t *testing.T) {
		tx := &externalTx{
			queryRowFn: func(context.Context, string, ...any) pgx.Row { return standaloneTokenErrorRow("token-1", hash[:], now) },
			execFn: func(context.Context, string, ...any) (pgconn.CommandTag, error) {
				return pgconn.CommandTag{}, errors.New("grant revoke failed")
			},
		}
		db := &fakeDB{t: t, beginFn: func(context.Context) (pgx.Tx, error) { return tx, nil }}
		_, err := newStore(db).RedeemStandaloneEnrollmentTokenAndEnrollHost(ctx, hash[:], now, enrollment)
		if err == nil || !strings.Contains(err.Error(), "enroll host revoke rotated grants") || tx.committed {
			t.Fatalf("grant revocation failure = %v committed=%v", err, tx.committed)
		}
	})

	t.Run("host upsert failure", func(t *testing.T) {
		execs := 0
		tx := &externalTx{
			queryRowFn: func(context.Context, string, ...any) pgx.Row { return standaloneTokenErrorRow("token-1", hash[:], now) },
			execFn: func(context.Context, string, ...any) (pgconn.CommandTag, error) {
				execs++
				if execs == 1 {
					return pgconn.NewCommandTag("UPDATE 0"), nil
				}
				return pgconn.CommandTag{}, errors.New("host write failed")
			},
		}
		db := &fakeDB{t: t, beginFn: func(context.Context) (pgx.Tx, error) { return tx, nil }}
		_, err := newStore(db).RedeemStandaloneEnrollmentTokenAndEnrollHost(ctx, hash[:], now, enrollment)
		if err == nil || !strings.Contains(err.Error(), "enroll host") || tx.committed {
			t.Fatalf("host upsert failure = %v committed=%v", err, tx.committed)
		}
	})
}

// TestStandaloneAdminReadsMapMissingKeysAndStorageFailures proves the admin
// plane distinguishes an empty key (ErrNotFound without a query) from a storage
// fault, which must stay an error so a snapshot reader never renders empty
// state for an unreadable node database.
func TestStandaloneAdminReadsMapMissingKeysAndStorageFailures(t *testing.T) {
	ctx := context.Background()
	boom := errors.New("storage failed")

	t.Run("credential requires a host id", func(t *testing.T) {
		if _, err := newStore(&fakeDB{t: t}).StandaloneHostCredential(ctx, ""); !errors.Is(err, ErrNotFound) {
			t.Fatalf("empty host credential = %v, want ErrNotFound", err)
		}
	})

	t.Run("credential read failure is surfaced", func(t *testing.T) {
		db := &fakeDB{t: t, queryRowFn: func(context.Context, string, ...any) pgx.Row { return externalRow{err: boom} }}
		if _, err := newStore(db).StandaloneHostCredential(ctx, "host-1"); !errors.Is(err, boom) {
			t.Fatalf("credential read failure = %v", err)
		}
	})

	t.Run("host listing failure is surfaced", func(t *testing.T) {
		db := &fakeDB{t: t, queryFn: func(context.Context, string, ...any) (pgx.Rows, error) { return nil, boom }}
		if _, err := newStore(db).ListStandaloneHosts(ctx); !errors.Is(err, boom) || !strings.Contains(err.Error(), "list standalone hosts") {
			t.Fatalf("host listing failure = %v", err)
		}
	})

	t.Run("host count failure is surfaced", func(t *testing.T) {
		db := &fakeDB{t: t, queryRowFn: func(context.Context, string, ...any) pgx.Row { return externalRow{err: boom} }}
		if _, err := newStore(db).StandaloneHostCount(ctx); !errors.Is(err, boom) || !strings.Contains(err.Error(), "count hosts") {
			t.Fatalf("host count failure = %v", err)
		}
	})

	t.Run("disable and enable require a host id", func(t *testing.T) {
		s := newStore(&fakeDB{t: t})
		if _, err := s.DisableStandaloneHost(ctx, "", time.Now().UTC()); !errors.Is(err, ErrNotFound) {
			t.Fatalf("empty host disable = %v, want ErrNotFound", err)
		}
		if err := s.EnableStandaloneHost(ctx, ""); !errors.Is(err, ErrNotFound) {
			t.Fatalf("empty host enable = %v, want ErrNotFound", err)
		}
	})
}
