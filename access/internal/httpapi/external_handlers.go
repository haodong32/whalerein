package httpapi

import (
	"context"
	"encoding/json"
	"errors"
	"io"
	"net/http"
	"strconv"
	"strings"
	"time"

	"github.com/whalerein/whalerein/access/internal/auth"
	"github.com/whalerein/whalerein/access/internal/external"
	"github.com/whalerein/whalerein/access/internal/store"
	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
)

// HostProofHeader carries the signed JSON Host ownership proof used by the
// proof-scoped enrollment status and credential-replacement endpoints.
const HostProofHeader = "X-Whalerein-Host-Proof"

// Stable errors for the external account endpoints.
var (
	errAuthorizationExpired  = errors.New("authorization expired")
	errAuthorizationRefused  = errors.New("authorization refused")
	errOperationConflict     = errors.New("operation conflict")
	errExternalNotConfigured = errors.New("external account mode is not configured")
)

// handleEnrollHost serves O3: it verifies a portable authorization and the
// Host's proof of possession before committing one enrollment.
func (s *Server) handleEnrollHost(w http.ResponseWriter, r *http.Request, _ map[string]string) {
	if s.deps.External == nil {
		s.writeError(w, r, errExternalNotConfigured)
		return
	}
	var request whalereinv1.HostEnrollmentRequest
	if err := s.decodeProto(w, r, &request); err != nil {
		s.writeError(w, r, err)
		return
	}
	response, err := s.deps.External.EnrollHost(r.Context(), &request)
	if err != nil {
		s.writeError(w, r, classifyExternal(err))
		return
	}
	s.writeProto(w, http.StatusOK, response)
}

// handleEnrollmentStatus serves O4 and never returns a credential.
func (s *Server) handleEnrollmentStatus(w http.ResponseWriter, r *http.Request, params map[string]string) {
	if s.deps.External == nil {
		s.writeError(w, r, errExternalNotConfigured)
		return
	}
	hostID := params["host_id"]
	if !validResourceID(hostID) {
		s.writeError(w, r, auth.ErrBadRequest)
		return
	}
	if err := s.externalReadAuth(r); err != nil {
		s.writeError(w, r, err)
		return
	}
	status, err := s.deps.External.EnrollmentStatus(r.Context(), hostID)
	if err != nil {
		s.writeError(w, r, classifyExternal(err))
		return
	}
	presence := "unavailable"
	switch status.GetState() {
	case whalereinv1.EnrollmentState_enrollment_pending, whalereinv1.EnrollmentState_enrollment_disabled:
		presence = "offline"
	case whalereinv1.EnrollmentState_enrollment_ready:
		if s.deps.HostPresence != nil {
			switch online, known := s.deps.HostPresence.HostPresence(hostID); {
			case known && online:
				presence = "online"
			case known:
				presence = "offline"
			}
		}
	}
	w.Header().Set("Cache-Control", "no-store")
	w.Header().Set("WhaleRein-Host-Presence", presence)
	s.writeProto(w, http.StatusOK, status)
}

// handleOperationStatus serves O6 and never returns a credential.
func (s *Server) handleOperationStatus(w http.ResponseWriter, r *http.Request, params map[string]string) {
	if s.deps.External == nil {
		s.writeError(w, r, errExternalNotConfigured)
		return
	}
	operationID := params["operation_id"]
	if !validResourceID(operationID) {
		s.writeError(w, r, auth.ErrBadRequest)
		return
	}
	if err := s.externalReadAuth(r); err != nil {
		s.writeError(w, r, err)
		return
	}
	status, err := s.deps.External.OperationStatus(r.Context(), operationID)
	if err != nil {
		s.writeError(w, r, classifyExternal(err))
		return
	}
	s.writeProto(w, http.StatusOK, status)
}

// handleHostEnrollmentProofStatus returns enrollment state to the original
// Host after it proves possession of the current enrollment signing key. It
// deliberately accepts only the Host proof: a bare host id or the admin bearer
// alone is refused.
func (s *Server) handleHostEnrollmentProofStatus(w http.ResponseWriter, r *http.Request, params map[string]string) {
	if s.deps.External == nil {
		s.writeError(w, r, errExternalNotConfigured)
		return
	}
	hostID := params["host_id"]
	if !validResourceID(hostID) {
		s.writeError(w, r, auth.ErrBadRequest)
		return
	}
	proof, err := requireHostProof(r)
	if err != nil {
		s.writeError(w, r, classifyExternal(err))
		return
	}
	status, err := s.deps.External.EnrollmentStatusForHost(r.Context(), hostID, proof)
	if err != nil {
		s.writeError(w, r, classifyExternal(err))
		return
	}
	s.writeProto(w, http.StatusOK, status)
}

// handleCredentialReplacement replaces one enrollment credential after the
// Host proof and a fresh portable authorization are both verified. The new
// credential is delivered exactly once.
func (s *Server) handleCredentialReplacement(w http.ResponseWriter, r *http.Request, params map[string]string) {
	if s.deps.External == nil {
		s.writeError(w, r, errExternalNotConfigured)
		return
	}
	hostID := params["host_id"]
	if !validResourceID(hostID) {
		s.writeError(w, r, auth.ErrBadRequest)
		return
	}
	proof, err := requireHostProof(r)
	if err != nil {
		s.writeError(w, r, classifyExternal(err))
		return
	}
	data, err := s.readJSONBody(w, r)
	if err != nil {
		s.writeError(w, r, err)
		return
	}
	var envelope struct {
		Authorization json.RawMessage `json:"authorization"`
	}
	if err := json.Unmarshal(data, &envelope); err != nil || len(envelope.Authorization) == 0 {
		s.writeError(w, r, errInvalidBody)
		return
	}
	authorization := &whalereinv1.ExternalAuthorization{}
	if err := decodeJSONMessage(envelope.Authorization, authorization); err != nil {
		s.writeError(w, r, err)
		return
	}
	replacement, err := s.deps.External.RecoverCredential(r.Context(), hostID, authorization, proof)
	if err != nil {
		s.writeError(w, r, classifyExternal(err))
		return
	}
	s.writeJSON(w, http.StatusOK, credentialReplacementResponse{
		Credential: issuedCredentialResponse{
			HostID:             replacement.Credential.HostID,
			MQTTURL:            replacement.Credential.MQTTURL,
			Username:           replacement.Credential.Username,
			Password:           replacement.Credential.Password,
			NodeID:             replacement.Credential.NodeID,
			Incarnation:        replacement.Credential.Incarnation,
			AuthorityPublicKey: replacement.Credential.AuthorityPublicKey,
		},
		State:    replacement.State,
		Revision: replacement.Revision,
	})
}

// handleHostOperationStatus reports one operation to the original Host with
// its scoped proof. It never returns a credential or a foreign operation.
func (s *Server) handleHostOperationStatus(w http.ResponseWriter, r *http.Request, params map[string]string) {
	if s.deps.External == nil {
		s.writeError(w, r, errExternalNotConfigured)
		return
	}
	hostID := params["host_id"]
	operationID := params["operation_id"]
	if !validResourceID(hostID) || !validResourceID(operationID) {
		s.writeError(w, r, auth.ErrBadRequest)
		return
	}
	proof, err := requireHostProof(r)
	if err != nil {
		s.writeError(w, r, err)
		return
	}
	expires := int64(0)
	if raw := strings.TrimSpace(r.URL.Query().Get("authorizationExpiresAtUnixMs")); raw != "" {
		value, parseErr := strconv.ParseInt(raw, 10, 64)
		if parseErr != nil || value < 0 {
			s.writeError(w, r, auth.ErrBadRequest)
			return
		}
		expires = value
	}
	scoped, ok := s.deps.External.(interface {
		OperationStatusForHost(context.Context, string, string, int64, external.HostOwnershipProof) (*whalereinv1.OperationStatus, error)
	})
	if !ok {
		s.writeError(w, r, errExternalNotConfigured)
		return
	}
	status, err := scoped.OperationStatusForHost(r.Context(), hostID, operationID, expires, proof)
	if err != nil {
		s.writeError(w, r, classifyExternal(err))
		return
	}
	s.writeJSON(w, http.StatusOK, status)
}

// handleDisableHostEnrollment durably disables one Host enrollment. It is an
// administrative operation and requires the deployment admin bearer.
func (s *Server) handleDisableHostEnrollment(w http.ResponseWriter, r *http.Request, params map[string]string) {
	if s.deps.External == nil {
		s.writeError(w, r, errExternalNotConfigured)
		return
	}
	hostID := params["host_id"]
	if !validResourceID(hostID) {
		s.writeError(w, r, auth.ErrBadRequest)
		return
	}
	token, err := bearerToken(r)
	if err != nil {
		s.writeError(w, r, err)
		return
	}
	if err := s.deps.Auth.AuthenticateAdmin(token); err != nil {
		s.writeError(w, r, err)
		return
	}
	var request removalEnforcementRequest
	if r.Body != nil {
		if err := decodeOptionalJSON(r.Body, &request); err != nil {
			s.writeError(w, r, errInvalidBody)
			return
		}
	}
	removal := external.RemovalRequest{RemovalOperationID: request.RemovalOperationID}
	if request.WorkspaceID != "" || request.EnrollmentOperationID != "" || request.EnrollmentRevision != "" {
		removal.Target = &store.RemovalTarget{
			WorkspaceID:           request.WorkspaceID,
			EnrollmentOperationID: request.EnrollmentOperationID,
			EnrollmentRevision:    request.EnrollmentRevision,
		}
	}
	remover, ok := s.deps.External.(interface {
		RemoveHost(context.Context, string, external.RemovalRequest) (external.RemovalReceipt, error)
	})
	if !ok {
		// A build that has not adopted the scoped removal contract still
		// supports the legacy bodyless disable for unscoped callers.
		if removal.Target != nil || removal.RemovalOperationID != "" {
			s.writeError(w, r, errExternalNotConfigured)
			return
		}
		disabledAt, legacyErr := s.deps.External.DisableHost(r.Context(), hostID)
		if legacyErr != nil {
			s.writeError(w, r, classifyExternal(legacyErr))
			return
		}
		s.writeJSON(w, http.StatusOK, disableEnrollmentResponse{
			State:      "disabled",
			DisabledAt: disabledAt.UTC().Format(time.RFC3339),
		})
		return
	}
	receipt, err := remover.RemoveHost(r.Context(), hostID, removal)
	if err != nil {
		s.writeError(w, r, classifyExternal(err))
		return
	}
	s.writeJSON(w, http.StatusOK, removalReceiptResponse{
		State:              receipt.State,
		RemovalOperationID: receipt.RemovalOperationID,
		DisabledAtUnixMs:   receipt.DisabledAt.UnixMilli(),
		RevocationCount:    receipt.RevocationCount(),
		Target: removalTargetResponse{
			WorkspaceID:           receipt.Target.WorkspaceID,
			HostID:                hostID,
			EnrollmentOperationID: receipt.Target.EnrollmentOperationID,
			EnrollmentRevision:    receipt.Target.EnrollmentRevision,
		},
		EnforcedAtUnixMs: enforcedAtMillis(receipt.EnforcedAt),
	})
}

// decodeOptionalJSON accepts an empty body as the legacy unscoped request.
func decodeOptionalJSON(body io.Reader, target any) error {
	data, err := io.ReadAll(io.LimitReader(body, 1<<20))
	if err != nil {
		return err
	}
	if len(strings.TrimSpace(string(data))) == 0 {
		return nil
	}
	return json.Unmarshal(data, target)
}

// requireHostProof parses the signed JSON proof header. A missing header is an
// authentication failure; a malformed one is an authorization refusal.
func requireHostProof(r *http.Request) (external.HostOwnershipProof, error) {
	raw := strings.TrimSpace(r.Header.Get(HostProofHeader))
	if raw == "" {
		return external.HostOwnershipProof{}, errMissingAuth
	}
	proof, err := external.ParseHostOwnershipProof(raw)
	if err != nil {
		return external.HostOwnershipProof{}, external.ErrProofInvalid
	}
	return proof, nil
}

type disableEnrollmentResponse struct {
	State      string `json:"state"`
	DisabledAt string `json:"disabledAt"`
}

type removalEnforcementRequest struct {
	RemovalOperationID    string `json:"removal_operation_id"`
	WorkspaceID           string `json:"workspace_id"`
	HostID                string `json:"host_id"`
	EnrollmentOperationID string `json:"enrollment_operation_id"`
	EnrollmentRevision    string `json:"enrollment_revision"`
}

type removalTargetResponse struct {
	WorkspaceID           string `json:"workspace_id"`
	HostID                string `json:"host_id"`
	EnrollmentOperationID string `json:"enrollment_operation_id"`
	EnrollmentRevision    string `json:"enrollment_revision"`
}

type removalReceiptResponse struct {
	State              string                `json:"state"`
	RemovalOperationID string                `json:"removal_operation_id"`
	DisabledAtUnixMs   int64                 `json:"disabled_at_unix_ms"`
	EnforcedAtUnixMs   int64                 `json:"enforced_at_unix_ms"`
	RevocationCount    int                   `json:"revocation_count"`
	Target             removalTargetResponse `json:"target"`
}

func enforcedAtMillis(at *time.Time) int64 {
	if at == nil {
		return 0
	}
	return at.UnixMilli()
}

type issuedCredentialResponse struct {
	HostID             string `json:"hostId"`
	MQTTURL            string `json:"mqttUrl"`
	Username           string `json:"username"`
	Password           string `json:"password"`
	NodeID             string `json:"nodeId,omitempty"`
	Incarnation        string `json:"incarnation,omitempty"`
	AuthorityPublicKey []byte `json:"authorityPublicKey,omitempty"`
}

type credentialReplacementResponse struct {
	Credential issuedCredentialResponse `json:"credential"`
	State      string                   `json:"state"`
	Revision   string                   `json:"revision"`
}

// externalReadAuth accepts the admin bearer for status reads.
//
// The contract also admits a Device bearer holding a grant to that Host, or
// the Host's own proof. The proof-scoped Host route exists separately; this
// build keeps the administrative read narrow instead of implying the wider
// device rule.
func (s *Server) externalReadAuth(r *http.Request) error {
	token, err := bearerToken(r)
	if err != nil {
		return err
	}
	return s.deps.Auth.AuthenticateAdmin(token)
}

// classifyExternal maps a refusal to a stable HTTP error.
func classifyExternal(err error) error {
	switch {
	case errors.Is(err, external.ErrAuthorizationExpired):
		return errAuthorizationExpired
	case errors.Is(err, external.ErrAuthorizationMismatch),
		errors.Is(err, external.ErrAuthorizationSignature),
		errors.Is(err, external.ErrProofInvalid),
		errors.Is(err, external.ErrProofExpired),
		errors.Is(err, external.ErrProofReplay),
		errors.Is(err, external.ErrKeyNotValid),
		errors.Is(err, external.ErrEnrollmentDisabled):
		return errAuthorizationRefused
	case errors.Is(err, external.ErrOperationConflict),
		errors.Is(err, store.ErrPairingFenced),
		errors.Is(err, store.ErrOperationConflict),
		errors.Is(err, store.ErrConflict),
		errors.Is(err, external.ErrStaleRevision):
		return errOperationConflict
	case errors.Is(err, external.ErrEnforcementUnavailable):
		return auth.ErrUnavailable
	case errors.Is(err, store.ErrNotFound), errors.Is(err, external.ErrNotFound):
		return errRouteNotFound
	default:
		return err
	}
}
