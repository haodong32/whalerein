package relay

import (
	"context"
	"fmt"
	"os"
	"path/filepath"
	"regexp"
	"strconv"
	"strings"
	"testing"

	"gopkg.in/yaml.v3"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
)

type attachmentAlertRule struct {
	Alert string `yaml:"alert"`
	Expr  string `yaml:"expr"`
}

type attachmentAlertFile struct {
	Groups []struct {
		Rules []attachmentAlertRule `yaml:"rules"`
	} `yaml:"groups"`
}

type resultLabelMatcher struct {
	op    string
	value string
	re    *regexp.Regexp
}

var resultLabelMatcherPattern = regexp.MustCompile(`result\s*(=~|!~|!=|=)\s*("(?:[^"\\]|\\.)*")`)

func (m resultLabelMatcher) matches(label string) bool {
	switch m.op {
	case "=":
		return label == m.value
	case "!=":
		return label != m.value
	case "=~":
		return m.re.MatchString(label)
	case "!~":
		return !m.re.MatchString(label)
	default:
		return false
	}
}

// TestAttachmentVerifyFailureAlertsCoverEveryFailureResult proves the Access
// verify-failure alerts match every failing result the Verify path can emit.
// A selector limited to missing|error silently drops provider corruption
// (conflict, mismatch) and objects without a content digest (unverifiable), so
// a node whose provider copy is wrong would never alert.
func TestAttachmentVerifyFailureAlertsCoverEveryFailureResult(t *testing.T) {
	cases := []struct {
		name    string
		backend *fakeBackend
		wantErr bool
	}{
		{name: "found", backend: &fakeBackend{statFound: true, statLength: 4, statDigest: digestOf([]byte("body"))}},
		{name: "missing", backend: &fakeBackend{statFound: false}, wantErr: true},
		{name: "error", backend: &fakeBackend{statFound: true, statLength: 4, statErr: ErrProviderUnavailable}, wantErr: true},
		{name: "conflict", backend: &fakeBackend{statFound: true, statLength: 5, statDigest: digestOf([]byte("body"))}, wantErr: true},
		{name: "unverifiable", backend: &fakeBackend{statFound: true, statLength: 4}, wantErr: true},
		{name: "mismatch", backend: &fakeBackend{statFound: true, statLength: 4, statDigest: digestOf([]byte("evil"))}, wantErr: true},
	}
	var failureLabels []string
	for _, test := range cases {
		service, _, metadata := newBackendService(t, test.backend)
		object := testObject()
		object.Purpose = whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_ATTACHMENT_PART.String()
		object.PartID = "part-1"
		metadata.grant = testGrant()
		metadata.objects[object.ObjectID] = object

		err := service.Verify(context.Background(), verifyRequest(object))
		if (err != nil) != test.wantErr {
			t.Fatalf("verify %s error = %v, want error=%t", test.name, err, test.wantErr)
		}
		emitted := gatherResultLabels(t, service, "whalerein_relay_attachment_verifications_total")
		if len(emitted) != 1 || emitted[0] != test.name {
			t.Fatalf("verify %s emitted result labels %v, want [%s]", test.name, emitted, test.name)
		}
		if test.name != "found" {
			failureLabels = append(failureLabels, test.name)
		}
	}

	rules := loadAttachmentAlertRules(t)
	rulesByAlert := make(map[string]string, len(rules))
	for _, rule := range rules {
		rulesByAlert[rule.Alert] = rule.Expr
	}
	var gaps []string
	for _, alertName := range []string{"WhaleReinAttachmentVerifyFailures", "WhaleReinAttachmentVerifyFailureRatio"} {
		expr, ok := rulesByAlert[alertName]
		if !ok {
			t.Fatalf("alert %s is missing from deploy/prometheus/attachment-alerts.yaml", alertName)
		}
		matchers := resultLabelMatchers(t, expr)
		if len(matchers) == 0 {
			gaps = append(gaps, fmt.Sprintf("%s: no result label matcher", alertName))
			continue
		}
		for _, label := range failureLabels {
			matched := false
			for _, matcher := range matchers {
				if matcher.matches(label) {
					matched = true
					break
				}
			}
			if !matched {
				gaps = append(gaps, fmt.Sprintf("%s does not match failing result %q", alertName, label))
			}
		}
		for _, matcher := range matchers {
			if matcher.matches("found") {
				gaps = append(gaps, fmt.Sprintf("%s also matches successful result %q", alertName, "found"))
			}
		}
	}
	if len(gaps) > 0 {
		t.Fatalf("%d alert-selector gap(s): %s", len(gaps), strings.Join(gaps, "; "))
	}
}

func gatherResultLabels(t *testing.T, service *Service, familyName string) []string {
	t.Helper()
	families, err := service.metrics.Registry.Gather()
	if err != nil {
		t.Fatalf("gather metrics: %v", err)
	}
	var labels []string
	for _, family := range families {
		if family.GetName() != familyName {
			continue
		}
		for _, metric := range family.GetMetric() {
			for _, label := range metric.GetLabel() {
				if label.GetName() == "result" {
					labels = append(labels, label.GetValue())
				}
			}
		}
	}
	return labels
}

func loadAttachmentAlertRules(t *testing.T) []attachmentAlertRule {
	t.Helper()
	path := filepath.Join("..", "..", "..", "..", "deploy", "prometheus", "attachment-alerts.yaml")
	raw, err := os.ReadFile(path)
	if err != nil {
		t.Fatalf("read attachment alerts: %v", err)
	}
	var file attachmentAlertFile
	if err := yaml.Unmarshal(raw, &file); err != nil {
		t.Fatalf("decode attachment alerts: %v", err)
	}
	var rules []attachmentAlertRule
	for _, group := range file.Groups {
		rules = append(rules, group.Rules...)
	}
	return rules
}

func resultLabelMatchers(t *testing.T, expr string) []resultLabelMatcher {
	t.Helper()
	matches := resultLabelMatcherPattern.FindAllStringSubmatch(expr, -1)
	matchers := make([]resultLabelMatcher, 0, len(matches))
	for _, match := range matches {
		value, err := strconv.Unquote(match[2])
		if err != nil {
			t.Fatalf("decode alert result matcher %q: %v", match[2], err)
		}
		matcher := resultLabelMatcher{op: match[1], value: value}
		if matcher.op == "=~" || matcher.op == "!~" {
			// PromQL regex matchers are fully anchored.
			matcher.re, err = regexp.Compile("^(?:" + value + ")$")
			if err != nil {
				t.Fatalf("compile alert result matcher %q: %v", value, err)
			}
		}
		matchers = append(matchers, matcher)
	}
	return matchers
}
