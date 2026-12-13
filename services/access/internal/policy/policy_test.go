package policy

import (
	"reflect"
	"strings"
	"testing"

	"github.com/whalerein/whalerein/services/access/internal/store"
)

func TestBuildHostPolicyListsOnlyItsOwnScopedTopics(t *testing.T) {
	connection := Build(KindHost, "h1", "", nil)
	if connection.Kind != KindHost || connection.HostID != "h1" || connection.DeviceID != "" || connection.Will != "" || connection.Revision != 0 {
		t.Fatalf("connection = %+v", connection)
	}
	want := []Entry{
		{Access: "read", Filter: "whalerein/v1/h/h1/presence"},
		{Access: "read", Filter: "whalerein/v1/h/h1/request"},
		{Access: "read", Filter: "whalerein/v1/h/h1/svc/self-status/request"},
		{Access: "subscribe", Filter: "whalerein/v1/h/h1/presence"},
		{Access: "subscribe", Filter: "whalerein/v1/h/h1/request"},
		{Access: "subscribe", Filter: "whalerein/v1/h/h1/svc/self-status/request"},
		{Access: "write", Filter: "whalerein/v1/h/h1/d/+/live"},
		{Access: "write", Filter: "whalerein/v1/h/h1/event"},
		{Access: "write", Filter: "whalerein/v1/h/h1/result"},
		{Access: "write", Filter: "whalerein/v1/h/h1/svc/self-status/reply"},
	}
	if !reflect.DeepEqual(connection.Entries, want) {
		t.Fatalf("entries = %+v", connection.Entries)
	}
}

func TestBuildHostPolicyEmitsGrantScopedDirectPreviewWrites(t *testing.T) {
	connection := Build(KindHost, "h1", "", []store.AdmissionGrant{
		{HostID: "h1", DeviceID: "d1", Active: true, GrantGeneration: 1},
		{HostID: "h1", DeviceID: "d2", Active: false, GrantGeneration: 2},
		{HostID: "h2", DeviceID: "d3", Active: true, GrantGeneration: 3},
	})
	want := []Entry{
		{Access: "read", Filter: "whalerein/v1/h/h1/presence"},
		{Access: "read", Filter: "whalerein/v1/h/h1/request"},
		{Access: "read", Filter: "whalerein/v1/h/h1/svc/self-status/request"},
		{Access: "subscribe", Filter: "whalerein/v1/h/h1/presence"},
		{Access: "subscribe", Filter: "whalerein/v1/h/h1/request"},
		{Access: "subscribe", Filter: "whalerein/v1/h/h1/svc/self-status/request"},
		{Access: "write", Filter: "whalerein/v1/h/h1/d/+/live"},
		{Access: "write", Filter: "whalerein/v1/h/h1/event"},
		{Access: "write", Filter: "whalerein/v1/h/h1/result"},
		{Access: "write", Filter: "whalerein/v1/h/h1/svc/self-status/reply"},
		{Access: "write", Revision: 1, HostID: "h1", Filter: "whalerein/v1/h/h1/d/d1/live"},
	}
	if !reflect.DeepEqual(connection.Entries, want) {
		t.Fatalf("entries = %+v", connection.Entries)
	}
	if connection.Revision != 1 {
		t.Fatalf("revision = %d", connection.Revision)
	}
}

func TestBuildDevicePolicyContainsOnlyActiveGrantTopics(t *testing.T) {
	connection := Build(KindDevice, "", "d1", []store.AdmissionGrant{
		{HostID: "h1", DeviceID: "d1", Active: true, GrantGeneration: 1},
		{HostID: "h2", DeviceID: "d1", Active: false, GrantGeneration: 2},
		{HostID: "", DeviceID: "d1", Active: true, GrantGeneration: 3},
		{HostID: "h1", DeviceID: "d1", Active: true, GrantGeneration: 4},
	})
	if connection.Kind != KindDevice || connection.DeviceID != "d1" || connection.Will != "" || connection.Revision != 1 {
		t.Fatalf("connection = %+v", connection)
	}
	want := []Entry{
		{Access: "read", Revision: 1, HostID: "h1", Filter: "whalerein/v1/h/h1/d/d1/event"},
		{Access: "read", Revision: 1, HostID: "h1", Filter: "whalerein/v1/h/h1/d/d1/live"},
		{Access: "read", Revision: 1, HostID: "h1", Filter: "whalerein/v1/h/h1/d/d1/notice"},
		{Access: "read", Revision: 1, HostID: "h1", Filter: "whalerein/v1/h/h1/d/d1/reply"},
		{Access: "subscribe", Revision: 1, HostID: "h1", Filter: "whalerein/v1/h/h1/d/d1/event"},
		{Access: "subscribe", Revision: 1, HostID: "h1", Filter: "whalerein/v1/h/h1/d/d1/live"},
		{Access: "subscribe", Revision: 1, HostID: "h1", Filter: "whalerein/v1/h/h1/d/d1/notice"},
		{Access: "subscribe", Revision: 1, HostID: "h1", Filter: "whalerein/v1/h/h1/d/d1/reply"},
		{Access: "write", Revision: 1, HostID: "h1", Filter: "whalerein/v1/h/h1/d/d1/query"},
		{Access: "write", Revision: 1, HostID: "h1", Filter: "whalerein/v1/h/h1/d/d1/ready"},
	}
	if !reflect.DeepEqual(connection.Entries, want) {
		t.Fatalf("entries = %+v", connection.Entries)
	}
}

func TestDeviceWithoutGrantsHasNoTopicAccess(t *testing.T) {
	connection := Build(KindDevice, "", "d1", nil)
	if connection.Revision != 0 || len(connection.Entries) != 0 {
		t.Fatal("device has topic access without a grant")
	}
}

func TestBuildAccessAndProbePoliciesHaveNoTopics(t *testing.T) {
	for _, kind := range []string{KindAccess, KindProbe} {
		connection := Build(kind, "h1", "d1", []store.AdmissionGrant{{HostID: "h1", DeviceID: "d1", Active: true}})
		if connection.Kind != kind || len(connection.Entries) != 0 || connection.Will != "" {
			t.Fatalf("%s connection = %+v", kind, connection)
		}
	}
}

func TestRevisionPacksGenerationComponentsMonotonically(t *testing.T) {
	cases := []struct {
		grant store.AdmissionGrant
		want  uint64
	}{
		{store.AdmissionGrant{GrantGeneration: 1}, 1},
		{store.AdmissionGrant{RevocationGeneration: 1}, 1 << 20},
		{store.AdmissionGrant{DeviceRevocationGeneration: 1}, 1 << 40},
		{store.AdmissionGrant{GrantGeneration: 5, RevocationGeneration: 2, DeviceRevocationGeneration: 1}, 1<<40 | 2<<20 | 5},
	}
	for _, tc := range cases {
		if got := Revision(tc.grant); got != tc.want {
			t.Fatalf("Revision(%+v) = %d, want %d", tc.grant, got, tc.want)
		}
	}
	if Revision(store.AdmissionGrant{DeviceRevocationGeneration: 1}) <= Revision(store.AdmissionGrant{RevocationGeneration: 1, GrantGeneration: 1 << 20}) {
		t.Fatal("device-wide revocation did not dominate host revocation")
	}
	if Revision(store.AdmissionGrant{RevocationGeneration: 1}) <= Revision(store.AdmissionGrant{GrantGeneration: 1}) {
		t.Fatal("host revocation did not dominate re-pairing")
	}
}

func TestDevicePolicyNeverContainsTheSelfStatusServiceSubtree(t *testing.T) {
	connection := Build(KindDevice, "", "d1", []store.AdmissionGrant{
		{HostID: "h1", DeviceID: "d1", Active: true, GrantGeneration: 9},
		{HostID: "h2", DeviceID: "d1", Active: true, GrantGeneration: 2},
	})
	for _, entry := range connection.Entries {
		if strings.Contains(entry.Filter, "/svc/") {
			t.Fatalf("device policy contains a service topic: %+v", entry)
		}
	}
	host := Build(KindHost, "h1", "", nil)
	var requestSubscribe, replyPublish bool
	for _, entry := range host.Entries {
		switch entry.Filter {
		case "whalerein/v1/h/h1/svc/self-status/request":
			requestSubscribe = requestSubscribe || (entry.Access == "subscribe" || entry.Access == "read")
		case "whalerein/v1/h/h1/svc/self-status/reply":
			replyPublish = replyPublish || entry.Access == "write"
		}
	}
	if !requestSubscribe || !replyPublish {
		t.Fatalf("host policy lacks the service lane: %+v", host.Entries)
	}
}
