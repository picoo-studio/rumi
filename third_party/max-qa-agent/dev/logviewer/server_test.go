package logviewer

import (
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"net/url"
	"os"
	"strings"
	"testing"
)

func TestViewerHTTP(t *testing.T) {
	f := newFixture(t, true)
	f.add(t, 1, requestJSON(developerMessage), responseJSON(workMessage, false))
	handler, err := NewHandler(f.root)
	if err != nil {
		t.Fatal(err)
	}
	for _, tt := range []struct {
		method string
		path   string
		status int
		part   string
	}{
		{"GET", "/", 200, "Context Lens"},
		{"GET", "/app.js", 200, "renderDiff"},
		{"GET", "/theme.js", 200, "context-lens.theme"},
		{"GET", "/pricing.js", 200, "context-lens.pricing.v1"},
		{"GET", "/styles.css", 200, ".diff-columns"},
		{"GET", "/api/sessions", 200, "session_fixture"},
		{"GET", "/api/sessions/session_fixture/rounds", 200, `"rounds":1`},
		{"GET", "/api/sessions/session_fixture/rounds/search", 200, `"ids":[1]`},
		{"GET", "/api/sessions/session_fixture/rounds/search?q=absent_ZQX9", 200, `"ids":[]`},
		{"GET", "/api/sessions/unknown/rounds/search?q=anything", 404, "log not found"},
		{"GET", "/api/sessions/session_fixture/rounds/1", 200, `"messages"`},
		{"GET", "/api/sessions/session_fixture/rounds/2", 404, "log not found"},
		{"GET", "/api/sessions/unknown/rounds", 404, "log not found"},
		{"GET", "/api/sessions/session_fixture/rounds/nope", 400, "positive integer"},
		{"GET", "/api/sessions/session_fixture/rounds/0", 400, "positive integer"},
		{"GET", "/api/sessions/session_fixture/rounds/-1", 400, "positive integer"},
		{"GET", "/api/unknown", 404, "API route not found"},
		{"GET", "/missing.js", 404, "404"},
		{"POST", "/api/sessions", 405, "Method Not Allowed"},
	} {
		t.Run(tt.method+" "+tt.path, func(t *testing.T) {
			recorder := httptest.NewRecorder()
			handler.ServeHTTP(recorder, httptest.NewRequest(tt.method, tt.path, nil))
			if recorder.Code != tt.status || !strings.Contains(recorder.Body.String(), tt.part) {
				t.Fatalf("HTTP %d, body %s; want %d containing %q", recorder.Code, recorder.Body.String(), tt.status, tt.part)
			}
			if tt.path == "/" && !strings.Contains(recorder.Body.String(), `<details id="timeline" class="panel chart-panel" open>`) {
				t.Fatal("context timeline must be expanded by default")
			}
			if tt.path == "/" {
				body := recorder.Body.String()
				if strings.Index(body, `id="timeline"`) > strings.Index(body, `class="panel sequence-panel"`) ||
					!strings.Contains(body, "上下文轨迹 · 全会话") {
					t.Fatal("global context timeline must precede both the request list and detail workspace")
				}
				if strings.Index(body, `class="panel sequence-panel"`) > strings.Index(body, `id="stats"`) ||
					strings.Count(body, `id="round-list"`) != 1 ||
					!strings.Contains(body, `id="round-order"`) || !strings.Contains(body, `data-list-edge="end"`) {
					t.Fatal("request sequence must precede auxiliary panels with order and navigation controls")
				}
				if strings.Contains(body, `<dialog id="request-inspector"`) || !strings.Contains(body, `<section id="request-inspector"`) ||
					!strings.Contains(body, `id="return-to-list"`) || !strings.Contains(body, `id="sequence-model"`) {
					t.Fatal("request details must be an inline inspector with list navigation, not a modal")
				}
				if strings.Index(body, `class="sequence-heading"`) >= strings.Index(body, `id="sequence-body"`) ||
					strings.Index(body, `id="sequence-body"`) >= strings.Index(body, `class="sequence-toolbar"`) ||
					strings.Index(body, `id="dialog-title"`) >= strings.Index(body, `id="inspector-body"`) {
					t.Fatal("panel titles must remain outside their scrolling content bodies")
				}
				for kind, panels := range map[string][]string{
					"statistics": {`id="session-summary"`, `id="session-path"`, `id="stats"`, `id="accounting-note"`, `id="model-costs"`, `id="warnings"`},
					"settings":   {`id="pricing"`, `id="auto-refresh"`},
				} {
					dialogStart := strings.Index(body, `<dialog id="session-`+kind+`"`)
					if dialogStart < strings.Index(body, `id="request-inspector"`) ||
						!strings.Contains(body, `id="open-session-`+kind+`"`) || !strings.Contains(body, `id="close-session-`+kind+`"`) {
						t.Fatalf("session %s must have a separate modal with open and close controls", kind)
					}
					dialogEnd := strings.Index(body[dialogStart:], "</dialog>") + dialogStart
					for _, panel := range panels {
						position := strings.Index(body, panel)
						if strings.Count(body, panel) != 1 || position <= dialogStart || position >= dialogEnd {
							t.Fatalf("panel must only appear inside the %s dialog: %s", kind, panel)
						}
					}
				}
				workspaceStart := strings.Index(body, `id="request-workspace"`)
				if workspaceStart < 0 || workspaceStart < strings.Index(body, `id="timeline"`) ||
					workspaceStart > strings.Index(body, `class="panel sequence-panel"`) ||
					!strings.Contains(body, `id="return-to-timeline"`) ||
					strings.Index(body, `class="page-footer"`) > strings.Index(body, `<dialog id="session-statistics"`) {
					t.Fatal("equal-height request panels and footer must form the final viewport-height workspace")
				}
				if !strings.Contains(body, `id="tab-usage" data-tab="usage"`) || strings.Contains(body, `id="dialog-source-notes"`) {
					t.Fatal("usage must have its own tab and source notes must not be duplicated")
				}
				for _, removed := range []string{`class="dev-tag"`, "SESSION / 会话", "统计与设置", `class="page-heading"`, "MODEL REQUEST SEQUENCE", "请求工作台", "顶部纵览全会话上下文", `id="tab-memory"`, `id="round-filters"`, `data-filter=`, `data-persistent-tab="history"`} {
					if strings.Contains(body, removed) {
						t.Fatalf("removed request controls must not be embedded: %s", removed)
					}
				}
				if !strings.Contains(body, `data-persistent-tab="memory"`) || !strings.Contains(body, `id="return-to-request"`) ||
					!strings.Contains(body, `id="tab-history"`) {
					t.Fatal("session memory and persisted context must remain accessible")
				}
				themeScript := strings.Index(body, `<script src="./theme.js"></script>`)
				stylesheet := strings.Index(body, `<link rel="stylesheet"`)
				if themeScript == -1 || stylesheet == -1 || themeScript > stylesheet {
					t.Fatal("theme preference must be restored before loading the stylesheet")
				}
				if !strings.Contains(body, `<html lang="zh-CN" data-theme="dark">`) || strings.Count(body, "data-theme-toggle") != 2 {
					t.Fatal("default dark theme and both page and dialog theme controls must be present")
				}
				for _, control := range []string{`id="message-role"`, `aria-describedby="message-search-help"`, `id="round-search-help"`, `id="context-volume"`, `data-metric="tokens"`, `id="chart-caption"`} {
					if !strings.Contains(body, control) {
						t.Fatalf("search and message-role controls must be accessible: missing %s", control)
					}
					pricingScript := strings.Index(body, `<script src="./pricing.js" defer></script>`)
					appScript := strings.Index(body, `<script src="./app.js" defer></script>`)
					if pricingScript == -1 || appScript <= pricingScript ||
						!strings.Contains(body, `id="pricing-form"`) || !strings.Contains(body, `id="accounting-note"`) {
						t.Fatal("pricing controls and cost calculation must load before the application")
					}
				}
			}
			if strings.HasPrefix(tt.path, "/api/") && recorder.Header().Get("Cache-Control") != "no-store" {
				t.Fatal("private API responses must not be cached")
			}
			if !strings.Contains(recorder.Header().Get("Content-Security-Policy"), "connect-src 'self'") {
				t.Fatal("responses must restrict access to third-party resources")
			}
			if strings.HasPrefix(tt.path, "/api/") && tt.status != http.StatusMethodNotAllowed {
				if !json.Valid(recorder.Body.Bytes()) {
					t.Fatalf("API must return JSON: %s", recorder.Body.String())
				}
			}
		})
	}
}

func TestRoundTimingHTTP(t *testing.T) {
	f := newFixture(t, true)
	f.add(t, 1, requestJSON(userMessage), responseJSON(workMessage, false))
	f.add(t, 2, requestJSON(userMessage), responseJSON(workMessage, false))
	if _, err := f.db.Exec("UPDATE model_logs SET request_time = ?, response_time = ? WHERE id = 1",
		"2026-11-02 15:00:00.123456789+08:00", "2026-11-02 15:00:01.358024679+08:00"); err != nil {
		t.Fatal(err)
	}
	handler, err := NewHandler(f.root)
	if err != nil {
		t.Fatal(err)
	}
	for _, suffix := range []string{"", "/1", "/2"} {
		t.Run("rounds"+suffix, func(t *testing.T) {
			recorder := httptest.NewRecorder()
			handler.ServeHTTP(recorder, httptest.NewRequest("GET", "/api/sessions/session_fixture/rounds"+suffix, nil))
			var body struct {
				Rounds []RoundSummary `json:"rounds"`
				Round  RoundSummary   `json:"round"`
			}
			if recorder.Code != http.StatusOK || json.Unmarshal(recorder.Body.Bytes(), &body) != nil {
				t.Fatalf("invalid current-layout timing response: %d %s", recorder.Code, recorder.Body)
			}
			if suffix == "" && len(body.Rounds) != 2 {
				t.Fatalf("overview must contain both rounds: got %d", len(body.Rounds))
			}
			if suffix == "/1" && body.Round.ID != 1 || suffix == "/2" && body.Round.ID != 2 {
				t.Fatalf("detail must return the requested round: got %d for %s", body.Round.ID, suffix)
			}
			rounds := body.Rounds
			if suffix != "" {
				rounds = []RoundSummary{body.Round}
			}
			for _, round := range rounds {
				if round.ID == 1 {
					if round.RTMillis == nil || *round.RTMillis != 1234.56789 ||
						round.RequestTime == nil || *round.RequestTime != "2026-11-02T07:00:00.123456789Z" ||
						round.ResponseTime == nil || *round.ResponseTime != "2026-11-02T07:00:01.358024679Z" {
						t.Fatalf("timing must be consistent across summary and detail APIs: %+v", round)
					}
				} else if round.ID != 2 || round.RTMillis != nil || round.RequestTime != nil || round.ResponseTime != nil {
					t.Fatalf("unrecorded timings must remain null: %+v", round)
				}
			}
			if suffix == "/2" && !strings.Contains(recorder.Body.String(), `"rt_ms":null`) {
				t.Fatal("unknown RT must be an explicit null, not omitted or zero")
			}
		})
	}
}

func TestRoundSearchFindsTextBeyondPreview(t *testing.T) {
	for _, inline := range []bool{false, true} {
		t.Run(map[bool]string{false: "indexed-files", true: "sqlite-json"}[inline], func(t *testing.T) {
			f := newFixture(t, inline)
			content := strings.Repeat("report details\n", 800) + "## 九、调研边界（如实说明）"
			message, err := json.Marshal(map[string]string{"role": "assistant", "content": content})
			if err != nil {
				t.Fatal(err)
			}
			f.add(t, 1, requestJSON(userMessage), responseJSON(workMessage, false))
			f.add(t, 535, requestJSON(userMessage), responseJSON(string(message), false))
			handler, err := NewHandler(f.root)
			if err != nil {
				t.Fatal(err)
			}
			overviewResponse := httptest.NewRecorder()
			handler.ServeHTTP(overviewResponse, httptest.NewRequest("GET", "/api/sessions/session_fixture/rounds", nil))
			if overviewResponse.Code != 200 || strings.Contains(overviewResponse.Body.String(), "调研边界") {
				t.Fatal("regression requires text outside the public summary, without sending full payloads in the overview")
			}
			recorder := httptest.NewRecorder()
			handler.ServeHTTP(recorder, httptest.NewRequest("GET", "/api/sessions/session_fixture/rounds/search?q="+url.QueryEscape("调研边界"), nil))
			var result struct {
				IDs []int64 `json:"ids"`
			}
			if err := json.Unmarshal(recorder.Body.Bytes(), &result); err != nil {
				t.Fatal(err)
			}
			if recorder.Code != 200 || len(result.IDs) != 1 || result.IDs[0] != 535 {
				t.Fatalf("complete response must remain searchable beyond its 150-character preview: HTTP %d %s", recorder.Code, recorder.Body.String())
			}
			if recorder.Header().Get("Cache-Control") != "no-store" {
				t.Fatal("search results must not be cached by the browser")
			}
		})
	}
}

func TestMaintenanceEvidenceHTTP(t *testing.T) {
	for _, tt := range []struct {
		name      string
		arguments string
		result    string
		confirmed bool
	}{
		{"only compaction", `{"actions":null,"continuation":"next"}`, "next", true},
		{"invalid continuation", `{"continuation":""}`, "工作记录维护遇到了一些错误：\r\nContinuation 不能为空或仅包含空白\r\n工作记录维护与上下文裁剪未执行！", false},
	} {
		t.Run(tt.name, func(t *testing.T) {
			f := newFixture(t, true)
			call := ToolCall{ID: "maintain-1", Name: "context.maintain", Arguments: tt.arguments}
			caller := toolCallMessage(t, call)
			f.add(t, 1, requestJSON(developerMessage, userMessage, workMessage, workResult), responseJSON(caller, false))
			messages := []string{developerMessage, userMessage}
			if !tt.confirmed {
				messages = append(messages, workMessage, workResult)
			}
			messages = append(messages, caller, toolResultMessage(t, call.ID, tt.result))
			f.add(t, 2, requestJSON(messages...), responseJSON(`{"role":"assistant","content":"done"}`, false))
			handler, err := NewHandler(f.root)
			if err != nil {
				t.Fatal(err)
			}
			recorder := httptest.NewRecorder()
			handler.ServeHTTP(recorder, httptest.NewRequest("GET", "/api/sessions/session_fixture/rounds/2", nil))
			var detail RoundDetail
			if recorder.Code != http.StatusOK || json.Unmarshal(recorder.Body.Bytes(), &detail) != nil {
				t.Fatalf("invalid maintenance response: %d %s", recorder.Code, recorder.Body)
			}
			if detail.Change == nil || detail.Change.Confirmed != tt.confirmed || len(detail.Change.Compactions) != 1 {
				t.Fatalf("incorrect maintenance evidence: %+v", detail.Change)
			}
			item := detail.Change.Compactions[0]
			if item.ToolName != "context.maintain" || item.Arguments != tt.arguments ||
				item.Continuation != map[bool]string{true: "next", false: ""}[tt.confirmed] ||
				(item.ArgumentsError == "") != tt.confirmed || item.Results[0].Content != tt.result {
				t.Fatalf("maintenance API fields must be preserved: %+v", item)
			}
			if tt.confirmed && !strings.Contains(recorder.Body.String(), `"actions":[]`) {
				t.Fatal("pure compaction must expose an empty action array, not null")
			}
			if !tt.confirmed && item.Status != "failed" {
				t.Fatalf("rejection must not look like success: %+v", item)
			}
		})
	}
}

func TestEmptyRootDoesNotCreateDatabases(t *testing.T) {
	root := t.TempDir()
	handler, err := NewHandler(root)
	if err != nil {
		t.Fatal(err)
	}
	recorder := httptest.NewRecorder()
	handler.ServeHTTP(recorder, httptest.NewRequest("GET", "/api/sessions", nil))
	var result struct {
		Sessions []Session `json:"sessions"`
	}
	if err := json.Unmarshal(recorder.Body.Bytes(), &result); err != nil {
		t.Fatal(err)
	}
	if result.Sessions == nil || len(result.Sessions) != 0 {
		t.Fatalf("empty roots must return an empty JSON array: %s", recorder.Body.String())
	}
	entries, err := os.ReadDir(root)
	if err != nil {
		t.Fatal(err)
	}
	if len(entries) != 0 {
		t.Fatalf("reading an empty root must not create files: %v", entries)
	}
}
