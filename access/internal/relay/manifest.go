package relay

import (
	"bytes"
	"encoding/json"
	"fmt"
)

// maxObjectParts is the S3 multipart upper bound and the declared contract
// limit. A larger manifest is rejected as invalid before any provider call.
const maxObjectParts = 10000

// validatePartIntents enforces the declared direct-upload manifest in s3 mode:
// non-empty, strictly 1..N ascending and contiguous, positive exact lengths,
// 16-byte MD5 values, at most maxObjectParts entries, and a total exactly
// equal to the signed whole-object ciphertext length.
func validatePartIntents(parts []PartIntent, total int64) error {
	if len(parts) == 0 {
		return fmt.Errorf("%w: part intents are required for the s3 backend", ErrInvalid)
	}
	if len(parts) > maxObjectParts {
		return fmt.Errorf("%w: part count exceeds %d", ErrInvalid, maxObjectParts)
	}
	if total <= 0 {
		return fmt.Errorf("%w: ciphertext length is invalid", ErrInvalid)
	}
	var sum int64
	for index, part := range parts {
		if part.Number != uint32(index+1) {
			return fmt.Errorf("%w: part numbers must be contiguous and ascending from 1", ErrInvalid)
		}
		if part.Bytes <= 0 {
			return fmt.Errorf("%w: every part length must be positive", ErrInvalid)
		}
		if len(part.MD5) != 16 {
			return fmt.Errorf("%w: every part md5 must be 16 bytes", ErrInvalid)
		}
		if part.Bytes > total-sum {
			return fmt.Errorf("%w: part lengths exceed the ciphertext length", ErrInvalid)
		}
		sum += part.Bytes
	}
	if sum != total {
		return fmt.Errorf("%w: part lengths must sum to the ciphertext length", ErrInvalid)
	}
	return nil
}

// validateCompletedParts requires the reported completion to match the frozen
// manifest exactly by number and byte count, with a non-empty provider ETag.
// Any difference is a contract mismatch, not a malformed request: the caller
// declared a different partition than the one Access bound.
func validateCompletedParts(parts []PartResult, manifest []PartIntent) error {
	if len(parts) != len(manifest) {
		return fmt.Errorf("%w: completed part count does not match the manifest", ErrContractMismatch)
	}
	for index, part := range parts {
		if part.Number != manifest[index].Number || part.Bytes != manifest[index].Bytes {
			return fmt.Errorf("%w: completed part does not match the frozen manifest", ErrContractMismatch)
		}
		if part.ETag == "" {
			return fmt.Errorf("%w: completed part is missing its etag", ErrContractMismatch)
		}
	}
	return nil
}

// partManifestEntry is the frozen manifest row written by the s3 adapter.
type partManifestEntry struct {
	Number uint32 `json:"number"`
	Bytes  int64  `json:"bytes"`
	MD5    []byte `json:"md5"`
}

// frozenManifest is the exact adapter-owned JSON shape: one versioned list of
// declared parts and the total ciphertext length. A different version or total
// means the object cannot be verified against its declaration.
type storedPartManifest struct {
	Version    int                 `json:"version"`
	Parts      []partManifestEntry `json:"parts"`
	TotalBytes int64               `json:"total_bytes"`
}

// decodePartManifest parses the frozen manifest stored by the s3 adapter. It
// returns ErrContractMismatch for an absent, malformed or inconsistent
// manifest because the object can no longer be verified against its declared
// partition.
func decodePartManifest(raw []byte) ([]PartIntent, error) {
	if len(bytes.TrimSpace(raw)) == 0 {
		return nil, fmt.Errorf("%w: object has no frozen part manifest", ErrContractMismatch)
	}
	var manifest storedPartManifest
	if err := json.Unmarshal(raw, &manifest); err != nil || manifest.Version != 1 {
		return nil, fmt.Errorf("%w: frozen part manifest is unreadable", ErrContractMismatch)
	}
	if manifest.TotalBytes <= 0 || len(manifest.Parts) == 0 {
		return nil, fmt.Errorf("%w: frozen part manifest is incomplete", ErrContractMismatch)
	}
	parts := make([]PartIntent, 0, len(manifest.Parts))
	for _, row := range manifest.Parts {
		parts = append(parts, PartIntent{
			Number: row.Number,
			Bytes:  row.Bytes,
			MD5:    append([]byte(nil), row.MD5...),
		})
	}
	if err := validatePartIntents(parts, manifest.TotalBytes); err != nil {
		return nil, fmt.Errorf("%w: frozen part manifest is invalid", ErrContractMismatch)
	}
	return parts, nil
}
