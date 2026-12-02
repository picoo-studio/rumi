package main

import (
	"context"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/modelcontextprotocol/go-sdk/mcp"
)

func TestSetupWizardEndToEndAndProjectIsolation(t *testing.T) {
	tmp := t.TempDir()
	if err := os.Mkdir(filepath.Join(tmp, "knowledge"), 0700); err != nil {
		t.Fatal(err)
	}
	if err := os.Mkdir(filepath.Join(tmp, "skills"), 0700); err != nil {
		t.Fatal(err)
	}
	cfgPath := filepath.Join(tmp, "config.json")
	if err := os.WriteFile(cfgPath, []byte(defaultBootstrapConfigJSON), 0600); err != nil {
		t.Fatal(err)
	}
	cfg, err := loadConfig(cfgPath)
	if err != nil {
		t.Fatal(err)
	}
	s, err := newSessionServer(cfg, nil)
	if err != nil {
		t.Fatal(err)
	}
	s.configPath = cfgPath
	t.Cleanup(s.Close)

	initial := testAPI(t, s, "GET", "/api/setup", "", 200)
	var state setupStateResponse
	if err := json.Unmarshal(initial.Body.Bytes(), &state); err != nil {
		t.Fatal(err)
	}
	if !state.NeedsSetup || state.Module.HasApiKey || state.Mind.HasToken || state.Todhorn.HasToken {
		t.Fatalf("expected unconfigured template state, got %+v", state)
	}
	if len(state.Projects) < 2 {
		t.Fatalf("expected built-in project presets, got %+v", state.Projects)
	}

	gateway := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path != "/models" || r.Header.Get("Authorization") != "Bearer sk-test-gateway-secret" {
			http.Error(w, "unauthorized", http.StatusUnauthorized)
			return
		}
		w.Header().Set("Content-Type", "application/json")
		_, _ = w.Write([]byte(`{"data":[{"id":"model-alpha"},{"id":"model-beta"}]}`))
	}))
	defer gateway.Close()

	probed := testAPI(t, s, "POST", "/api/setup/probe-models",
		`{"baseUrl":"`+gateway.URL+`","apiKey":"sk-test-gateway-secret"}`, 200)
	if !strings.Contains(probed.Body.String(), "model-alpha") {
		t.Fatalf("probe-models response missing model-alpha: %s", probed.Body.String())
	}

	mindServer := mcp.NewServer(&mcp.Implementation{Name: "mind-mock", Version: "1"}, nil)
	mindServer.AddTool(&mcp.Tool{Name: "get_document", InputSchema: map[string]any{"type": "object"}},
		func(context.Context, *mcp.CallToolRequest) (*mcp.CallToolResult, error) {
			return &mcp.CallToolResult{Content: []mcp.Content{&mcp.TextContent{Text: "ok"}}}, nil
		})
	mindHandler := mcp.NewStreamableHTTPHandler(func(*http.Request) *mcp.Server { return mindServer }, nil)
	mindHTTP := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Header.Get("Authorization") != "Bearer ut_mock_personal_token_12345" {
			http.Error(w, "unauthorized", http.StatusUnauthorized)
			return
		}
		mindHandler.ServeHTTP(w, r)
	}))
	defer mindHTTP.Close()

	testAPI(t, s, "POST", "/api/setup/test-mind",
		`{"url":"`+mindHTTP.URL+`","token":"ut_mock_personal_token_12345"}`, 200)

	todhornHTTP := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Header.Get("X-Token") != "eyJ_mock_todhorn_x_token" {
			http.Error(w, "unauthorized", http.StatusUnauthorized)
			return
		}
		w.Header().Set("Content-Type", "application/json")
		_, _ = w.Write([]byte(`{"success":true,"data":{"total":42}}`))
	}))
	defer todhornHTTP.Close()

	todhornCheck := testAPI(t, s, "POST", "/api/setup/test-todhorn",
		`{"token":"eyJ_mock_todhorn_x_token","baseUrl":"`+todhornHTTP.URL+`"}`, 200)
	if !strings.Contains(todhornCheck.Body.String(), "42") {
		t.Fatalf("unexpected todhorn check response: %s", todhornCheck.Body.String())
	}

	saveBody := `{
		"module":{"baseUrl":"` + gateway.URL + `","apiKey":"sk-test-gateway-secret","models":["model-alpha","model-beta"],"isChatModel":true},
		"tools":{"androidMcp":false,"playwright":true,"appTraceMcp":false},
		"mind":{"enabled":true,"url":"` + mindHTTP.URL + `","token":"ut_mock_personal_token_12345"},
		"todhorn":{"token":"eyJ_mock_todhorn_x_token"},
		"projectPasswords":{"restaurant":"rest-pass-secret-999","gpos":"gpos-pass-secret-888"},
		"autoReviewKnowledge":true
	}`
	saved := testAPI(t, s, "POST", "/api/setup", saveBody, 200)
	if strings.Contains(saved.Body.String(), "sk-test-gateway-secret") ||
		strings.Contains(saved.Body.String(), "ut_mock_personal_token_12345") ||
		strings.Contains(saved.Body.String(), "eyJ_mock_todhorn_x_token") ||
		strings.Contains(saved.Body.String(), "rest-pass-secret-999") {
		t.Fatal("setup API leaked raw secret values in response")
	}
	var updated setupStateResponse
	if err := json.Unmarshal(saved.Body.Bytes(), &updated); err != nil {
		t.Fatal(err)
	}
	if updated.NeedsSetup || !updated.Module.HasApiKey || !updated.Mind.HasToken || !updated.Todhorn.HasToken {
		t.Fatalf("expected configured state after save, got %+v", updated)
	}

	// Verify playwright was persisted, then disable local npx spawn before creating an offline unit-test session.
	if !updated.Tools.Playwright {
		t.Fatal("expected playwright toggle to be enabled")
	}
	preserveBody := `{
		"module":{"baseUrl":"` + gateway.URL + `","apiKey":"","models":["model-beta"],"isChatModel":true},
		"tools":{"androidMcp":false,"playwright":false,"appTraceMcp":false},
		"mind":{"enabled":true,"url":"` + mindHTTP.URL + `","token":""},
		"todhorn":{"token":""},
		"autoReviewKnowledge":false
	}`
	preserved := testAPI(t, s, "POST", "/api/setup", preserveBody, 200)
	if err := json.Unmarshal(preserved.Body.Bytes(), &updated); err != nil {
		t.Fatal(err)
	}
	if !updated.Module.HasApiKey || !updated.Mind.HasToken || !updated.Todhorn.HasToken {
		t.Fatalf("blank secret fields wiped previously saved credentials: %+v", updated)
	}

	// Creating a GPOS session must inject GPOS_WEB_PASS and must NOT leak RESTAURANT_WEB_PASS.
	created := testAPI(t, s, "POST", "/api/sessions", `{"name":"gpos-smoke","project":"gpos"}`, 201)
	var sessInfo sessionInfo
	if err := json.Unmarshal(created.Body.Bytes(), &sessInfo); err != nil {
		t.Fatal(err)
	}
	entry := s.sessions[sessInfo.ID]
	if got := entry.session.Workspace().GetEnv("GPOS_WEB_PASS"); got != "gpos-pass-secret-888" {
		t.Fatalf("GPOS_WEB_PASS = %q, want gpos-pass-secret-888", got)
	}
	if got := entry.session.Workspace().GetEnv("RESTAURANT_WEB_PASS"); got != "" {
		t.Fatalf("RESTAURANT_WEB_PASS leaked into gpos session: %q", got)
	}
}
