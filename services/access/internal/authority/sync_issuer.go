package authority

import (
	"context"
	"errors"
	"fmt"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	accesssync "github.com/whalerein/whalerein/services/access/internal/sync"
)

// SyncIssuer implements AuthorityIssuer over the durable node sync channel.
// One renewal batch carries exactly one item for this milestone.
type SyncIssuer struct {
	Client *accesssync.Client
	// Timeout bounds one synchronous request. Zero uses the client's configured
	// request timeout.
	Timeout time.Duration
}

// RefusalError reports a definitive Cloud refusal of one renewal item. The
// error code and reason use the same vocabulary as the old HTTP handler.
type RefusalError struct {
	Code   whalereinv1.ErrorCode
	Reason string
}

func (e *RefusalError) Error() string {
	if e == nil {
		return "authority: renewal refused"
	}
	code := e.Code.String()
	switch {
	case e.Reason != "" && e.Code != whalereinv1.ErrorCode_error_code_unspecified:
		return fmt.Sprintf("authority: renewal refused: %s (%s)", e.Reason, code)
	case e.Reason != "":
		return "authority: renewal refused: " + e.Reason
	case e.Code != whalereinv1.ErrorCode_error_code_unspecified:
		return fmt.Sprintf("authority: renewal refused (%s)", code)
	default:
		return "authority: renewal refused"
	}
}

func (i *SyncIssuer) timeout() time.Duration {
	if i.Timeout > 0 {
		return i.Timeout
	}
	return i.Client.RequestTimeout()
}

// Authority requests one Cloud-signed permit. A response item with an
// authority is success; an item with only a reason/error code is a definitive
// refusal; a transport error or timeout is transient and leaves the durable
// request for the worker to retry.
func (i *SyncIssuer) Authority(ctx context.Context, request *whalereinv1.AuthorityRenewalRequest) (*whalereinv1.ScopedAuthority, error) {
	if request == nil {
		return nil, errors.New("authority: renewal request is required")
	}
	if i == nil || i.Client == nil {
		return nil, errors.New("authority: sync client is not configured")
	}
	payload := &whalereinv1.NodeSyncPayload{
		Body: &whalereinv1.NodeSyncPayload_AuthorityRenewal{
			AuthorityRenewal: &whalereinv1.AuthorityRenewalBatch{
				Items: []*whalereinv1.AuthorityRenewalRequest{request},
			},
		},
	}
	response, err := i.Client.Request(ctx, accesssync.KindAuthorityRenewal, payload,
		time.Now().Add(i.timeout()))
	if err != nil {
		return nil, err
	}
	batch := response.GetAuthorityRenewalResponse()
	if batch == nil || len(batch.GetItems()) == 0 {
		return nil, errors.New("authority: authority response is empty")
	}
	item := batch.GetItems()[0]
	if permit := item.GetAuthority(); permit != nil {
		return permit, nil
	}
	if item.GetErrorCode() == whalereinv1.ErrorCode_error_code_unspecified && item.GetReason() == "" {
		return nil, errors.New("authority: authority response is empty")
	}
	return nil, &RefusalError{Code: item.GetErrorCode(), Reason: item.GetReason()}
}
