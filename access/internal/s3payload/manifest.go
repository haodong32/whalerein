package s3payload

import (
	"encoding/json"
	"fmt"
)

// versionedPartManifest is the frozen JSON stored in the payload row. Freezing
// the declaration before CreateMultipartUpload means a restart can validate the
// receiver's completion receipt without trusting a new request body.
type versionedPartManifest struct {
	Version int            `json:"version"`
	Parts   []manifestPart `json:"parts"`
	Total   int64          `json:"total_bytes"`
}

type manifestPart struct {
	Number uint32 `json:"number"`
	Bytes  int64  `json:"bytes"`
	MD5    []byte `json:"md5"`
}

const partManifestVersion = 1

func encodePartManifest(parts []PartIntent, total int64) ([]byte, error) {
	manifest := versionedPartManifest{
		Version: partManifestVersion,
		Parts:   make([]manifestPart, len(parts)),
		Total:   total,
	}
	for index, part := range parts {
		manifest.Parts[index] = manifestPart{
			Number: part.Number,
			Bytes:  part.Bytes,
			MD5:    append([]byte(nil), part.MD5...),
		}
	}
	raw, err := json.Marshal(manifest)
	if err != nil {
		return nil, fmt.Errorf("%w: manifest encoding failed", ErrInvalid)
	}
	return raw, nil
}

func decodePartManifest(raw []byte) (versionedPartManifest, error) {
	if len(raw) == 0 {
		return versionedPartManifest{}, fmt.Errorf("%w: part manifest is missing", ErrConflict)
	}
	var manifest versionedPartManifest
	if err := json.Unmarshal(raw, &manifest); err != nil {
		return versionedPartManifest{}, fmt.Errorf("%w: part manifest is unreadable", ErrConflict)
	}
	if manifest.Version != partManifestVersion || len(manifest.Parts) == 0 {
		return versionedPartManifest{}, fmt.Errorf("%w: part manifest version is unsupported", ErrConflict)
	}
	intents := make([]PartIntent, len(manifest.Parts))
	for index, part := range manifest.Parts {
		intents[index] = PartIntent{Number: part.Number, Bytes: part.Bytes, MD5: part.MD5}
	}
	if err := validateParts(intents, manifest.Total); err != nil {
		return versionedPartManifest{}, fmt.Errorf("%w: frozen part manifest is invalid", ErrConflict)
	}
	return manifest, nil
}

// matchPartResults validates the completion receipt against the frozen
// manifest. A structural problem in the receipt is invalid_argument; a receipt
// that is well formed but does not describe the reservation is conflict.
func matchPartResults(manifest versionedPartManifest, parts []PartResult) error {
	if len(parts) == 0 {
		return fmt.Errorf("%w: completed parts are required", ErrInvalid)
	}
	if len(parts) > maxParts {
		return fmt.Errorf("%w: too many completed parts", ErrInvalid)
	}
	var total int64
	for index, part := range parts {
		if part.Number != uint32(index+1) {
			return fmt.Errorf("%w: completed part numbers must be contiguous from one", ErrInvalid)
		}
		if part.Bytes <= 0 {
			return fmt.Errorf("%w: completed part bytes must be positive", ErrInvalid)
		}
		if total > maxInt64-part.Bytes {
			return fmt.Errorf("%w: completed part bytes overflow", ErrInvalid)
		}
		total += part.Bytes
		if !validETag(part.ETag) {
			return fmt.Errorf("%w: completed part etag is invalid", ErrInvalid)
		}
	}
	if total != manifest.Total || len(parts) != len(manifest.Parts) {
		return fmt.Errorf("%w: completed parts do not match the frozen manifest", ErrContractMismatch)
	}
	for index, part := range parts {
		declared := manifest.Parts[index]
		if part.Number != declared.Number || part.Bytes != declared.Bytes {
			return fmt.Errorf("%w: completed parts do not match the frozen manifest", ErrContractMismatch)
		}
	}
	return nil
}

// validETag requires a non-empty, printable provider token. It does not require
// quotes: some S3-compatible providers differ, and the value is only echoed
// back to the provider that issued it.
func validETag(etag string) bool {
	if etag == "" || len(etag) > 512 {
		return false
	}
	for _, char := range etag {
		if char < 0x21 || char > 0x7e {
			return false
		}
	}
	return true
}

const maxInt64 = int64(^uint64(0) >> 1)
