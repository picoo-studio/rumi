package core

import "testing"

func TestStreamingDisabledMatches(t *testing.T) {
	mc := ModelClient{nonStreamModels: []string{"workbuddy/deepseek-v4.1-flash", "workbuddy/*", "  ", ""}}
	cases := []struct {
		model string
		want  bool
	}{
		{"workbuddy/deepseek-v4.1-flash", true},
		{"workbuddy/auto", true},
		{"qwenwork-enterprise/pro", false},
		{"copilot/gpt-5.6-sol", false},
	}
	for _, c := range cases {
		if got := mc.streamingDisabled(c.model); got != c.want {
			t.Fatalf("streamingDisabled(%q) = %v, want %v", c.model, got, c.want)
		}
	}
	if (&ModelClient{}).streamingDisabled("workbuddy/deepseek-v4.1-flash") {
		t.Fatal("empty nonStreamModels must keep streaming enabled")
	}
}
