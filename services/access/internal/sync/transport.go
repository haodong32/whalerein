package sync

import (
	"bytes"
	"context"
	"errors"
	"io"
	"net/http"
	"strings"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"google.golang.org/protobuf/encoding/protojson"
	"google.golang.org/protobuf/proto"
)

const syncPath = "/api/v1/nodes/sync"

func protojsonMarshal(message proto.Message) ([]byte, error) {
	return protojson.Marshal(message)
}

func protojsonUnmarshal(raw []byte, message proto.Message) error {
	return protojson.UnmarshalOptions{DiscardUnknown: true}.Unmarshal(raw, message)
}

// post sends one proto3 JSON sync request. The long-poll timeout includes the
// requested hold plus the ordinary request budget, so a broken proxy can never
// park the loop forever.
func (c *Client) post(ctx context.Context, message *whalereinv1.NodeSyncRequest, timeout time.Duration) (*whalereinv1.NodeSyncResponse, error) {
	raw, err := protojsonMarshal(message)
	if err != nil {
		c.resetHello()
		return nil, errors.New("sync: encode request")
	}
	callCtx, cancel := context.WithTimeout(ctx, timeout)
	defer cancel()
	request, err := http.NewRequestWithContext(callCtx, http.MethodPost,
		strings.TrimRight(c.config.BaseURL, "/")+syncPath, bytes.NewReader(raw))
	if err != nil {
		c.resetHello()
		return nil, errors.New("sync: build request")
	}
	request.Header.Set("Authorization", "Bearer "+c.config.Token)
	request.Header.Set("Content-Type", "application/json")
	request.Header.Set("Accept", "application/json")
	response, err := c.http.Do(request)
	if err != nil {
		// The hello was consumed from the nextHello cache but the account
		// service never accepted the request. Resend it on the retry; an
		// unregistered incarnation would otherwise answer 409 forever.
		c.resetHello()
		return nil, err
	}
	defer func() { _ = response.Body.Close() }()
	if response.StatusCode/100 != 2 {
		body, _ := io.ReadAll(io.LimitReader(response.Body, 512))
		c.resetHello()
		return nil, &HTTPError{StatusCode: response.StatusCode, Body: strings.TrimSpace(string(body))}
	}
	body, err := io.ReadAll(io.LimitReader(response.Body, maxResponseBytes))
	if err != nil {
		c.resetHello()
		return nil, errors.New("sync: read response")
	}
	out := &whalereinv1.NodeSyncResponse{}
	if len(bytes.TrimSpace(body)) == 0 {
		return out, nil
	}
	if err := protojsonUnmarshal(body, out); err != nil {
		c.resetHello()
		return nil, errors.New("sync: decode response")
	}
	if c.config.OnSuccess != nil {
		c.config.OnSuccess(c.clock())
	}
	return out, nil
}

// holdPressure reports the proxy failures that mean the requested hold is too
// long for the path: 504, 524 and a connection reset.
func holdPressure(err error) bool {
	if err == nil {
		return false
	}
	var httpErr *HTTPError
	if errors.As(err, &httpErr) {
		return httpErr.StatusCode == http.StatusGatewayTimeout || httpErr.StatusCode == 524
	}
	message := strings.ToLower(err.Error())
	return strings.Contains(message, "connection reset") || strings.Contains(message, "reset by peer")
}
