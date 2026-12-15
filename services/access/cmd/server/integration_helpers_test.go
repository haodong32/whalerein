package main

import (
	"bytes"
	"fmt"
	"net/http"
	"testing"
	"time"
)

func waitFor(t *testing.T, timeout time.Duration, condition func() bool) error {
	t.Helper()
	deadline := time.Now().Add(timeout)
	for time.Now().Before(deadline) {
		if condition() {
			return nil
		}
		time.Sleep(20 * time.Millisecond)
	}
	return fmt.Errorf("condition not met within %s", timeout)
}

func readBody(t *testing.T, response *http.Response) string {
	t.Helper()
	if response == nil {
		return ""
	}
	data, _ := ioReadAll(response.Body)
	_ = response.Body.Close()
	return data
}

func ioReadAll(reader interface{ Read([]byte) (int, error) }) (string, error) {
	var buffer bytes.Buffer
	_, err := buffer.ReadFrom(reader)
	return buffer.String(), err
}
