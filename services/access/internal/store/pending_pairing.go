package store

import (
	"context"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
)

// PairingApproval returns the FINISH digest and last host decision for one
// pending operation. It never stores the Noise proof or device credential.
func (s *Store) PairingApproval(ctx context.Context, claimID string) ([]byte, whalereinv1.PairingClaimStatus, error) {
	var digest []byte
	var status int32
	err := s.db.QueryRow(ctx, `SELECT finish_hash, status FROM pending_pairing_approvals WHERE claim_id=$1`, claimID).Scan(&digest, &status)
	return digest, whalereinv1.PairingClaimStatus(status), wrapRequestScan(err)
}

// SavePairingApproval binds subsequent polls to the first verified FINISH.
func (s *Store) SavePairingApproval(ctx context.Context, claimID string, digest []byte, status whalereinv1.PairingClaimStatus) error {
	tag, err := s.db.Exec(ctx, `
		INSERT INTO pending_pairing_approvals (claim_id,finish_hash,status)
		VALUES ($1,$2,$3)
		ON CONFLICT (claim_id) DO UPDATE SET status=excluded.status
		WHERE pending_pairing_approvals.finish_hash=excluded.finish_hash`,
		claimID, digest, int32(status))
	if err != nil {
		return err
	}
	if tag.RowsAffected() != 1 {
		return ErrConflict
	}
	return nil
}
