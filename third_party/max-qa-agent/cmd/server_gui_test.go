package main

import (
	"encoding/json"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestServerHostsGUI(t *testing.T) {
	s := testServer(t, "")
	result := testAPI(t, s, "GET", "/", "", 200)
	if !strings.HasPrefix(result.Header().Get("Content-Type"), "text/html") ||
		!strings.Contains(result.Body.String(), "<title>会话中心 — MAX QA Agent</title>") ||
		!strings.Contains(result.Body.String(), `aria-label="MAX QA Agent 工作台"`) ||
		!strings.Contains(result.Body.String(), `/assets/sessions.mjs`) ||
		!strings.Contains(result.Body.String(), `id="newSessionForm"`) {
		t.Fatal("session center was not served")
	}
	if strings.Contains(result.Body.String(), `id="chatForm"`) ||
		strings.Contains(result.Body.String(), `id="workspacePage"`) ||
		strings.Contains(result.Body.String(), `/assets/workspace.mjs`) {
		t.Fatal("session center includes workspace content")
	}
	if !strings.Contains(result.Body.String(), `<dialog class="session-dialog" id="newSessionDialog"`) ||
		!strings.Contains(result.Body.String(), `id="newSessionButton"`) ||
		strings.Contains(result.Body.String(), `id="refreshSessions"`) ||
		strings.Contains(result.Body.String(), `class="session-intro"`) {
		t.Fatal("session center must use a centered list and modal creation")
	}
	if !strings.Contains(result.Body.String(), `id="deleteSessionDialog"`) ||
		!strings.Contains(result.Body.String(), `id="confirmDeleteButton"`) {
		t.Fatal("session deletion confirmation was not served")
	}
	workspace := testAPI(t, s, "GET", "/workspace?session=selected-id", "", 200)
	if !strings.HasPrefix(workspace.Header().Get("Content-Type"), "text/html") ||
		!strings.Contains(workspace.Body.String(), "<title>MAX QA Agent 工作台</title>") ||
		!strings.Contains(workspace.Body.String(), "<strong>智能测试助手</strong>") ||
		!strings.Contains(workspace.Body.String(), `id="chatForm"`) ||
		!strings.Contains(workspace.Body.String(), `id="workspacePage" hidden`) ||
		!strings.Contains(workspace.Body.String(), `id="closePreviewButton"`) ||
		!strings.Contains(workspace.Body.String(), `id="uploadMenu"`) ||
		!strings.Contains(workspace.Body.String(), `id="overwriteFolderDialog"`) ||
		!strings.Contains(workspace.Body.String(), `id="deleteFileDialog"`) ||
		!strings.Contains(workspace.Body.String(), `id="confirmDeleteFileButton"`) ||
		!strings.Contains(workspace.Body.String(), `id="fileMenuDeleteButton"`) ||
		!strings.Contains(workspace.Body.String(), `id="fileMenuAddButton"`) ||
		!strings.Contains(workspace.Body.String(), `id="fileMenuRenameButton"`) ||
		!strings.Contains(workspace.Body.String(), `id="renameFileDialog"`) ||
		!strings.Contains(workspace.Body.String(), `id="environmentButton"`) ||
		!strings.Contains(workspace.Body.String(), `id="environmentDialog"`) ||
		!strings.Contains(workspace.Body.String(), `id="environmentForm"`) ||
		!strings.Contains(workspace.Body.String(), `id="environmentEditDialog"`) ||
		!strings.Contains(workspace.Body.String(), `id="modelButton"`) ||
		!strings.Contains(workspace.Body.String(), `aria-controls="modelMenu"`) ||
		!strings.Contains(workspace.Body.String(), `id="modelMenu" role="listbox"`) ||
		!strings.Contains(workspace.Body.String(), `id="cancelEnvironmentEditButton"`) ||
		!strings.Contains(workspace.Body.String(), `class="environment-panel"`) ||
		!strings.Contains(workspace.Body.String(), `id="folderUpload" type="file" webkitdirectory`) ||
		!strings.Contains(workspace.Body.String(), `class="workarea preview-closed"`) ||
		!strings.Contains(workspace.Body.String(), `/assets/workspace.mjs`) {
		t.Fatal("workspace page was not served")
	}
	if strings.Contains(workspace.Body.String(), `id="sessionHome"`) ||
		strings.Contains(workspace.Body.String(), `id="newSessionForm"`) ||
		strings.Contains(workspace.Body.String(), `/assets/sessions.mjs`) {
		t.Fatal("workspace includes session center content")
	}
	mainEnvironment, editor, found := strings.Cut(workspace.Body.String(), `<dialog class="session-dialog" id="environmentEditDialog"`)
	_, mainEnvironment, mainFound := strings.Cut(mainEnvironment, `<dialog class="session-dialog" id="environmentDialog"`)
	if !found || !mainFound || strings.Contains(mainEnvironment, `id="environmentForm"`) ||
		strings.Contains(mainEnvironment, `id="environmentValue"`) ||
		!strings.Contains(editor, `id="environmentForm"`) || !strings.Contains(editor, `id="environmentValue"`) {
		t.Fatal("environment editing must use its own dialog, not the management list")
	}
	for _, removed := range []string{`id="backToSessions"`, `id="readonlyBadge"`, `id="previewMode"`, `id="sourceMode"`, `id="modelSelect"`, `id="attachButton"`, `id="welcome"`, `class="chat-empty"`, `id="refreshFiles"`, `id="refreshButton"`, `class="breadcrumb"`, `id="currentContext"`, `id="removeContext"`} {
		if strings.Contains(workspace.Body.String(), removed) {
			t.Fatalf("workspace still includes removed control: %s", removed)
		}
	}
	for _, path := range []string{"/workspace", "/workspace?session="} {
		redirect := testAPI(t, s, "GET", path, "", 307)
		if redirect.Header().Get("Location") != "/" {
			t.Fatalf("missing selection did not redirect home: %s", path)
		}
	}
	redirect := testAPI(t, s, "GET", "/?session=selected-id", "", 307)
	if redirect.Header().Get("Location") != "/workspace?session=selected-id" {
		t.Fatal("legacy workspace link did not redirect")
	}
	for _, asset := range []string{"sessions.mjs", "workspace.mjs", "shared.mjs", "protocol.mjs", "render.mjs", "qa.mjs", "styles.css", "vendor/marked.mjs", "vendor/marked.LICENSE"} {
		testAPI(t, s, "GET", "/assets/"+asset, "", 200)
	}
	testAPI(t, s, "GET", "/assets/app.mjs", "", 404)
	if strings.Contains(result.Body.String(), "Hero.tsx") || strings.Contains(result.Body.String(), "shareButton") {
		t.Fatal("GUI still includes mock project data or excluded features")
	}
	testAPI(t, s, "GET", "/assets/protocol.test.mjs", "", 404)
	testAPI(t, s, "GET", "/assets/qa.test.mjs", "", 404)
	testAPI(t, s, "GET", "/not-a-page", "", 404)
	testAPI(t, s, "GET", "/core/session.go", "", 404)
}

func TestServerHostsLogViewer(t *testing.T) {
	s := testServer(t, "")
	for _, path := range []string{"/", "/workspace?session=selected-id"} {
		page := testAPI(t, s, "GET", path, "", 200).Body.String()
		if !strings.Contains(page, `id="visualizationButton" href="/dev/" target="_blank" rel="noopener noreferrer"`) ||
			!strings.Contains(page, `<use href="#i-chart"/>`) {
			t.Fatalf("%s is missing the new-tab log viewer button", path)
		}
	}
	redirect := testAPI(t, s, "GET", "/dev", "", 307)
	if redirect.Header().Get("Location") != "/dev/" {
		t.Fatal("viewer prefix must redirect to its directory URL for relative resources")
	}
	page := testAPI(t, s, "GET", "/dev/", "", 200)
	if !strings.Contains(page.Body.String(), "Context Lens") ||
		!strings.Contains(page.Body.String(), `src="./app.js"`) ||
		!strings.Contains(page.Body.String(), `href="./styles.css"`) {
		t.Fatal("viewer page or prefix-relative resources were not served")
	}
	for _, asset := range []string{"app.js", "theme.js", "pricing.js", "styles.css"} {
		response := testAPI(t, s, "GET", "/dev/"+asset, "", 200)
		if response.Header().Get("Cache-Control") != "no-store" {
			t.Fatalf("viewer asset %s lost its cache policy", asset)
		}
	}
	id := createTestSession(t, s)
	catalog := testAPI(t, s, "GET", "/dev/api/sessions", "", 200)
	var viewer struct {
		Root     string `json:"root"`
		Sessions []struct {
			ID   string `json:"id"`
			Path string `json:"path"`
		} `json:"sessions"`
	}
	if err := json.Unmarshal(catalog.Body.Bytes(), &viewer); err != nil {
		t.Fatal(err)
	}
	root, err := filepath.EvalSymlinks(s.config.Dir)
	if err != nil {
		t.Fatal(err)
	}
	if viewer.Root != root || len(viewer.Sessions) != 1 || viewer.Sessions[0].Path != filepath.Join(root, filepath.Base(s.sessions[id].dir)) {
		t.Fatalf("viewer is not using the configured session directory: %+v", viewer)
	}
	viewerBase := "/dev/api/sessions/" + viewer.Sessions[0].ID
	testAPI(t, s, "GET", viewerBase+"/rounds", "", 200)
	testAPI(t, s, "GET", viewerBase+"/history?limit=1", "", 200)
	testAPI(t, s, "GET", viewerBase+"/rounds/search?q=absent", "", 200)
	testAPI(t, s, "POST", viewerBase+"/rounds", "", 405)
	testAPI(t, s, "GET", "/dev/api/missing", "", 404)
	testAPI(t, s, "GET", "/dev/core/session.go", "", 404)
	sessions := testAPI(t, s, "GET", "/api/sessions", "", 200).Body.String()
	if !strings.HasPrefix(sessions, "[") || !strings.Contains(sessions, id) {
		t.Fatal("viewer routes interfered with the session API")
	}
}

func TestServerRestoresMetadataAndEnvironment(t *testing.T) {
	s := testServer(t, "")
	id := createTestSession(t, s)
	base := "/api/sessions/" + id
	testAPI(t, s, "PATCH", base+"/env", `{"LOCAL":"persisted-environment-value"}`, 200)
	testAPI(t, s, "PUT", base+"/files?path=original.txt", "kept", 204)
	history := testAPI(t, s, "GET", base+"/messages", "", 200).Body.String()
	info, err := os.Stat(filepath.Join(s.sessions[id].dir, sessionMetadataFile))
	if err != nil {
		t.Fatal(err)
	}
	if info.Mode().Perm() != 0600 {
		t.Fatalf("metadata permissions: %v", info.Mode().Perm())
	}
	s.Close()
	config := s.config
	config.Env = map[string]string{"SHARED": "different-default-value"}
	restored, err := newSessionServer(config, nil)
	if err != nil {
		t.Fatal(err)
	}
	defer restored.Close()
	result := testAPI(t, restored, "GET", "/api/sessions", "", 200)
	var sessions []sessionInfo
	if err := json.Unmarshal(result.Body.Bytes(), &sessions); err != nil || len(sessions) != 1 || sessions[0].ID != id || sessions[0].State != "closed" {
		t.Fatalf("restored registry: %s (%v)", result.Body.String(), err)
	}
	testAPI(t, restored, "POST", base+"/resume", "", 200)
	envResult := testAPI(t, restored, "GET", base+"/env", "", 200)
	var env map[string]string
	if err := json.Unmarshal(envResult.Body.Bytes(), &env); err != nil {
		t.Fatal(err)
	}
	if env["LOCAL"] != "persisted-environment-value" || env["SHARED"] != "initial-secret-value" {
		t.Fatalf("restored env: %v", env)
	}
	if got := restored.sessions[id].session.Workspace().GetEnv("LOCAL"); got != "persisted-environment-value" {
		t.Fatalf("restored core environment: %q", got)
	}
	if got := testAPI(t, restored, "GET", base+"/messages", "", 200).Body.String(); got != history {
		t.Fatal("history changed after server restart")
	}
	if got := testAPI(t, restored, "GET", base+"/file?path=original.txt", "", 200).Body.String(); got != "kept" {
		t.Fatal("user file changed after server restart")
	}
}

func TestServerRejectsCorruptMetadata(t *testing.T) {
	s := testServer(t, "")
	id := createTestSession(t, s)
	path := filepath.Join(s.sessions[id].dir, sessionMetadataFile)
	s.Close()
	if err := os.WriteFile(path, []byte(`{"env":`), 0600); err != nil {
		t.Fatal(err)
	}
	if restored, err := newSessionServer(s.config, nil); err == nil {
		restored.Close()
		t.Fatal("corrupt persisted metadata was silently accepted")
	}
}

func TestServerEnvironmentPersistenceFailureIsAtomic(t *testing.T) {
	s := testServer(t, "")
	id := createTestSession(t, s)
	entry := s.sessions[id]
	path := filepath.Join(entry.dir, sessionMetadataFile)
	if err := os.Remove(path); err != nil {
		t.Fatal(err)
	}
	if err := os.Mkdir(path, 0700); err != nil {
		t.Fatal(err)
	}
	testAPI(t, s, "PATCH", "/api/sessions/"+id+"/env", `{"LOCAL":"must-not-be-applied"}`, 500)
	if entry.env["LOCAL"] != "local-secret-value" || entry.session.Workspace().GetEnv("LOCAL") != "local-secret-value" {
		t.Fatal("environment changed despite persistence failure")
	}
}

func waitFileChange(t *testing.T, next func() socketEvent, path, operation string) socketEvent {
	t.Helper()
	for {
		event := next()
		if event.Type == "error" {
			t.Fatalf("file watcher failed: %+v", event)
		}
		if event.Type == "files_changed" && event.Path == path && strings.Contains(event.Operation, operation) {
			if event.Operation == "" {
				t.Fatal("file event has no operation")
			}
			return event
		}
	}
}

func TestServerWatchesExternalAndNestedFileChangesWhileBusy(t *testing.T) {
	modelURL, calls := blockingModel(t)
	s := testServer(t, modelURL)
	httpServer := httptest.NewServer(s)
	t.Cleanup(httpServer.Close)
	id := createTestSession(t, s)
	base := "/api/sessions/" + id
	testAPI(t, s, "PUT", base+"/files?path=existing/nested/file.txt", "before", 204)
	events := connectSessionSocket(t, httpServer.URL, id, "events")
	expectEvent(t, events, "ready", "", 0)
	next := func() socketEvent { return nextEvent(t, events) }
	chat := connectSocket(t, httpServer.URL, id)
	submit(t, chat, "busy", "watch while busy")
	expectEvent(t, chat, "started", "busy", 0)
	call := nextModelCall(t, calls)
	defer close(call.release)
	root := filepath.Join(s.sessions[id].dir, "user")
	if err := os.WriteFile(filepath.Join(root, "existing/nested/file.txt"), []byte("external update"), 0600); err != nil {
		t.Fatal(err)
	}
	waitFileChange(t, next, "existing/nested/file.txt", "WRITE")
	if got := testAPI(t, s, "GET", base+"/file?path=existing/nested/file.txt", "", 200).Body.String(); got != "external update" {
		t.Fatal("GUI cannot read the external update during execution")
	}
	if err := os.MkdirAll(filepath.Join(root, "new/deep"), 0700); err != nil {
		t.Fatal(err)
	}
	waitFileChange(t, next, "new", "CREATE")
	if err := os.WriteFile(filepath.Join(root, "new/deep/created.txt"), []byte("new"), 0600); err != nil {
		t.Fatal(err)
	}
	waitFileChange(t, next, "new/deep/created.txt", "CREATE")
	if err := os.Rename(filepath.Join(root, "new/deep/created.txt"), filepath.Join(root, "new/deep/renamed.txt")); err != nil {
		t.Fatal(err)
	}
	waitFileChange(t, next, "new/deep/renamed.txt", "CREATE")
	if err := os.Remove(filepath.Join(root, "new/deep/renamed.txt")); err != nil {
		t.Fatal(err)
	}
	waitFileChange(t, next, "new/deep/renamed.txt", "REMOVE")
	testAPI(t, s, "GET", base+"/messages", "", 200)
}
