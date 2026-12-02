package main

import (
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"

	"github.com/coder/websocket/wsjson"
)

func TestWorkspaceRequiresExplicitSessionSelection(t *testing.T) {
	s := testServer(t, "")
	for _, body := range []string{"", "{}", "null", `{"id":""}`, `{"extra":1}`} {
		testAPI(t, s, "POST", "/api/workspace/open", body, 400)
	}
	testAPI(t, s, "POST", "/api/workspace/open", `{"id":"missing"}`, 404)
	if len(s.sessions) != 0 {
		t.Fatal("opening without a selection created a default session")
	}
}

func TestWorkspaceOpensSelectedSessionAcrossConcurrentTabs(t *testing.T) {
	s := testServer(t, "")
	first := createTestSession(t, s)
	selected := createTestSession(t, s)
	body := `{"id":"` + selected + `"}`
	var wg sync.WaitGroup
	responses := make(chan *httptest.ResponseRecorder, 6)
	for range 6 {
		wg.Add(1)
		go func() {
			defer wg.Done()
			result := httptest.NewRecorder()
			s.ServeHTTP(result, httptest.NewRequest("POST", "/api/workspace/open", strings.NewReader(body)))
			responses <- result
		}()
	}
	wg.Wait()
	close(responses)
	for result := range responses {
		var workspace struct {
			Session sessionInfo `json:"session"`
			Models  []string    `json:"models"`
		}
		if err := json.Unmarshal(result.Body.Bytes(), &workspace); err != nil || result.Code != 200 {
			t.Fatalf("open workspace: %d %s (%v)", result.Code, result.Body.String(), err)
		}
		if workspace.Session.ID != selected || len(workspace.Models) != 1 || workspace.Models[0] != "test-model" {
			t.Fatalf("inconsistent workspace: %+v", workspace)
		}
	}
	if len(s.sessions) != 2 {
		t.Fatal("opening multiple tabs created multiple sessions")
	}
	testAPI(t, s, "POST", "/api/sessions/"+first+"/close", "", 200)
	testAPI(t, s, "POST", "/api/sessions/"+selected+"/close", "", 200)
	testAPI(t, s, "POST", "/api/workspace/open", body, 200)
	if s.sessions[selected].info().State != "active" {
		t.Fatal("workspace did not resume the existing session")
	}
	if s.sessions[first].info().State != "closed" {
		t.Fatal("opening a session resumed a different session")
	}
}

func TestWorkspaceConfiguredModelSwitching(t *testing.T) {
	modelURL, calls := blockingModel(t)
	s := testServer(t, modelURL)
	s.config.Module.Models = []string{"test-model", "alternate-model"}
	s.config.Module.IsChatModel = true
	s.config.Module.ApiKey = "fixture-api-key-not-for-browser"
	id := createTestSession(t, s)
	workspace := testAPI(t, s, "POST", "/api/workspace/open", `{"id":"`+id+`"}`, 200)
	var catalog struct {
		Models []string `json:"models"`
	}
	if err := json.Unmarshal(workspace.Body.Bytes(), &catalog); err != nil ||
		len(catalog.Models) != 2 || catalog.Models[0] != "test-model" || catalog.Models[1] != "alternate-model" {
		t.Fatalf("configured model catalog: %+v %v", catalog, err)
	}
	if strings.Contains(workspace.Body.String(), s.config.Module.ApiKey) ||
		strings.Contains(workspace.Body.String(), "apiKey") {
		t.Fatal("workspace exposed model credentials")
	}
	server := httptest.NewServer(s)
	defer server.Close()
	conn := connectSocket(t, server.URL, id)
	before := len(s.sessions[id].session.HistoryMessage())
	if err := wsjson.Write(t.Context(), conn, postRequest{ID: "invalid", Input: "do not execute", Model: "unconfigured"}); err != nil {
		t.Fatal(err)
	}
	expectEvent(t, conn, "error", "invalid", 400)
	if len(s.sessions[id].session.HistoryMessage()) != before {
		t.Fatal("invalid model committed a user message")
	}
	select {
	case <-calls:
		t.Fatal("invalid model reached the provider")
	default:
	}
	for _, model := range []string{"alternate-model", ""} {
		if err := wsjson.Write(t.Context(), conn, postRequest{ID: "selected", Input: "synthetic model selection only", Model: model}); err != nil {
			t.Fatal(err)
		}
		expectEvent(t, conn, "started", "selected", 0)
		call := nextModelCall(t, calls)
		var request struct {
			Model string `json:"model"`
		}
		if err := json.Unmarshal([]byte(call.body), &request); err != nil {
			t.Fatal(err)
		}
		want := model
		if want == "" {
			want = "test-model"
		}
		if request.Model != want {
			t.Fatalf("provider received %q, want %q", request.Model, want)
		}
		close(call.release)
		for {
			event := nextEvent(t, conn)
			if event.Type == "chunk" {
				continue
			}
			if event.Type != "done" || event.ID != "selected" {
				t.Fatalf("model selection failed: %+v", event)
			}
			break
		}
	}
}

func TestWorkspaceContextValidatedBeforePosting(t *testing.T) {
	modelURL, calls := blockingModel(t)
	s := testServer(t, modelURL)
	server := httptest.NewServer(s)
	t.Cleanup(server.Close)
	id := createTestSession(t, s)
	base := "/api/sessions/" + id
	testAPI(t, s, "PUT", base+"/files?path=src/current.go", "package example", 204)
	testAPI(t, s, "PUT", base+"/files?path=attachment.txt", "attached text", 204)
	socket := connectSocket(t, server.URL, id)
	for _, path := range []string{"../context.db", "/etc/passwd", "missing.txt", "src"} {
		if err := wsjson.Write(t.Context(), socket, postRequest{ID: "invalid", Input: "invalid context", CurrentFile: path}); err != nil {
			t.Fatal(err)
		}
		expectEvent(t, socket, "error", "invalid", 400)
	}
	for _, name := range []string{"missing", "SESSION_DIR", "SESSION_USER_DIR", "${LOCAL}", ""} {
		if err := wsjson.Write(t.Context(), socket, postRequest{ID: "invalid-env", Input: "invalid context", Environment: []string{name}}); err != nil {
			t.Fatal(err)
		}
		expectEvent(t, socket, "error", "invalid-env", 400)
	}
	before := testAPI(t, s, "GET", base+"/messages", "", 200).Body.String()
	if strings.Contains(before, "invalid context") {
		t.Fatal("invalid context was saved to history")
	}
	testAPI(t, s, "PUT", base+"/files?path=empty&directory=true", "", 204)
	request := postRequest{ID: "valid", Input: "inspect files", CurrentFile: "src/current.go", Attachments: []string{"attachment.txt", "src/", "empty/"}, Environment: []string{"LOCAL"}}
	if err := wsjson.Write(t.Context(), socket, request); err != nil {
		t.Fatal(err)
	}
	expectEvent(t, socket, "started", "valid", 0)
	call := nextModelCall(t, calls)
	for _, expected := range []string{"inspect files", "${SESSION_USER_DIR}/src/current.go", "${SESSION_USER_DIR}/attachment.txt", "${SESSION_USER_DIR}/src/", "${SESSION_USER_DIR}/empty/", "${LOCAL}"} {
		if !strings.Contains(call.body, expected) {
			t.Fatalf("model input missing %q: %s", expected, call.body)
		}
	}
	if strings.Contains(call.body, "local-secret-value") {
		t.Fatal("environment reference leaked its actual value to the model")
	}
	if err := wsjson.Write(t.Context(), socket, postRequest{ID: "busy-env", Input: "invalid context", Environment: []string{"LOCAL"}}); err != nil {
		t.Fatal(err)
	}
	expectEvent(t, socket, "error", "busy-env", 409)
	close(call.release)
	finishPost(t, socket, "valid")
	history := testAPI(t, s, "GET", base+"/messages", "", 200).Body.String()
	if !strings.Contains(history, "${LOCAL}") || strings.Contains(history, "local-secret-value") || strings.Contains(history, "invalid context") {
		t.Fatal("history did not preserve symbolic environment context")
	}
}

func TestWorkspaceEnvironmentReferenceContext(t *testing.T) {
	s := testServer(t, "")
	id := createTestSession(t, s)
	base := "/api/sessions/" + id
	testAPI(t, s, "PUT", base+"/files?path=note.txt", "file content", 204)
	names := []string{"LOCAL", "账户", "__proto__"}
	values := make(map[string]string)
	for i := 0; i < 17; i++ {
		names = append(names, fmt.Sprintf("ENV_%d", i))
	}
	for _, name := range names {
		values[name] = "reference-test-value-" + name + "-end"
	}
	body, err := json.Marshal(values)
	if err != nil {
		t.Fatal(err)
	}
	testAPI(t, s, "PATCH", base+"/env", string(body), 200)
	for _, tc := range []struct {
		name        string
		environment []string
		attachments []string
		invalid     bool
	}{
		{"only-environment", names[:3], nil, false},
		{"twenty-environment", names, nil, false},
		{"twenty-mixed", names[:19], []string{"note.txt"}, false},
		{"over-limit-mixed", names, []string{"note.txt"}, true},
		{"over-limit-environment", append(append([]string{}, names...), "LOCAL"), nil, true},
		{"unknown-environment", []string{"not-defined"}, nil, true},
		{"symbol-is-not-a-name", []string{"${LOCAL}"}, nil, true},
		{"invalid-file-with-environment", names[:1], []string{"../context.db"}, true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			request := postRequest{Input: "unchanged draft\n", Attachments: tc.attachments, Environment: tc.environment}
			err := preparePost(s.sessions[id], &request)
			if tc.invalid {
				if err == nil || request.Input != "unchanged draft\n" {
					t.Fatal("invalid context was accepted or changed the input")
				}
				return
			}
			if err != nil {
				t.Fatal(err)
			}
			raw := strings.TrimSuffix(strings.TrimPrefix(request.Input, "unchanged draft\n\n\n<workspace-context>\n"), "\n</workspace-context>")
			var context struct {
				Attachments []string `json:"attachments"`
				Environment []string `json:"environment"`
			}
			if err := json.Unmarshal([]byte(raw), &context); err != nil {
				t.Fatal(err)
			}
			if len(context.Environment) != len(tc.environment) || len(context.Attachments) != len(tc.attachments) {
				t.Fatalf("incorrect reference counts: %+v", context)
			}
			for i, name := range tc.environment {
				if context.Environment[i] != "${"+name+"}" || strings.Contains(request.Input, values[name]) {
					t.Fatal("context must contain symbolic environment references only")
				}
			}
		})
	}
}

func TestHistoryConditionalRequests(t *testing.T) {
	modelURL, calls := blockingModel(t)
	s := testServer(t, modelURL)
	server := httptest.NewServer(s)
	t.Cleanup(server.Close)
	id := createTestSession(t, s)
	path := "/api/sessions/" + id + "/messages"
	initial := testAPI(t, s, "GET", path, "", 200)
	etag := initial.Header().Get("ETag")
	if etag == "" || initial.Header().Get("Cache-Control") != "private, no-cache" {
		t.Fatal("history is missing conditional validation headers")
	}
	for _, value := range []string{etag, "W/" + etag, `"other", ` + etag, "*"} {
		request := httptest.NewRequest("GET", path, nil)
		request.Header.Set("If-None-Match", value)
		response := httptest.NewRecorder()
		s.ServeHTTP(response, request)
		if response.Code != 304 || response.Body.Len() != 0 || response.Header().Get("ETag") != etag {
			t.Fatalf("unchanged history must return an empty 304 response: %d", response.Code)
		}
	}
	socket := connectSocket(t, server.URL, id)
	if err := wsjson.Write(t.Context(), socket, postRequest{ID: "change-history", Input: "new history"}); err != nil {
		t.Fatal(err)
	}
	expectEvent(t, socket, "started", "change-history", 0)
	call := nextModelCall(t, calls)
	close(call.release)
	finishPost(t, socket, "change-history")
	request := httptest.NewRequest("GET", path, nil)
	request.Header.Set("If-None-Match", etag)
	response := httptest.NewRecorder()
	s.ServeHTTP(response, request)
	if response.Code != 200 || response.Header().Get("ETag") == etag || !strings.Contains(response.Body.String(), "new history") {
		t.Fatal("changed history was incorrectly treated as unchanged")
	}
}

func TestWorkspacePreviewsFilesWithRelativeResources(t *testing.T) {
	s := testServer(t, "")
	id := createTestSession(t, s)
	base := "/api/sessions/" + id
	testAPI(t, s, "PUT", base+"/files?path=site/index.html", `<link rel="stylesheet" href="style.css"><h1>preview</h1>`, 204)
	testAPI(t, s, "PUT", base+"/files?path=site/style.css", `h1 {color:red}`, 204)
	page := testAPI(t, s, "GET", base+"/preview/site/index.html", "", 200)
	if !strings.Contains(page.Header().Get("Content-Type"), "text/html") ||
		!strings.Contains(page.Header().Get("Content-Security-Policy"), "sandbox") ||
		page.Header().Get("Content-Disposition") != "" {
		t.Fatalf("invalid preview response: %v", page.Header())
	}

	testAPI(t, s, "GET", base+"/preview/site/style.css", "", 200)
	testAPI(t, s, "GET", base+"/preview/site", "", 400)
	outside := t.TempDir()
	if err := os.WriteFile(filepath.Join(outside, "secret.html"), []byte("outside"), 0600); err != nil {
		t.Fatal(err)
	}
	if err := os.Symlink(outside, filepath.Join(s.sessions[id].dir, "user", "escape")); err != nil {
		t.Fatal(err)
	}
	result := httptest.NewRecorder()
	s.ServeHTTP(result, httptest.NewRequest(http.MethodGet, base+"/preview/escape/secret.html", nil))
	if result.Code < 400 {
		t.Fatal("preview escaped user directory")
	}
}

func TestWorkspaceDirectoryReferencesDoNotExpandFiles(t *testing.T) {
	s := testServer(t, "")
	id := createTestSession(t, s)
	entry := s.sessions[id]
	base := "/api/sessions/" + id
	testAPI(t, s, "PUT", base+"/files?path=project&directory=true", "", 204)
	testAPI(t, s, "PUT", base+"/files?path=empty&directory=true", "", 204)
	for i := range 25 {
		path := filepath.Join(entry.session.Workspace().SessionUserDir(), "project", fmt.Sprintf("%d.txt", i))
		if err := os.WriteFile(path, []byte("not automatically included"), 0600); err != nil {
			t.Fatal(err)
		}
	}
	request := postRequest{Input: "inspect directories", Attachments: []string{"project/", "empty/"}}
	if err := preparePost(entry, &request); err != nil {
		t.Fatal(err)
	}
	for _, path := range []string{"${SESSION_USER_DIR}/project/", "${SESSION_USER_DIR}/empty/"} {
		if !strings.Contains(request.Input, path) {
			t.Fatalf("directory reference missing: %s", request.Input)
		}
	}
	if strings.Contains(request.Input, "not automatically included") || strings.Contains(request.Input, "0.txt") {
		t.Fatal("folder contents were expanded into context")
	}
	outside := t.TempDir()
	if err := os.Symlink(outside, filepath.Join(entry.session.Workspace().SessionUserDir(), "escape")); err != nil {
		t.Fatal(err)
	}
	for _, path := range []string{"../outside/", "/outside/", "missing/", "escape/"} {
		request := postRequest{Input: "unchanged", Attachments: []string{path}}
		if err := preparePost(entry, &request); err == nil || request.Input != "unchanged" {
			t.Fatalf("invalid directory context accepted or input changed: %q, %v", path, err)
		}
	}
	if err := preparePost(entry, &postRequest{Input: "file only", CurrentFile: "project/"}); err == nil {
		t.Fatal("legacy currentFile accepted a directory")
	}
	tooMany := postRequest{Input: "unchanged", Attachments: make([]string, 21)}
	if err := preparePost(entry, &tooMany); err == nil || tooMany.Input != "unchanged" {
		t.Fatal("attachment limit was not retained")
	}
}
