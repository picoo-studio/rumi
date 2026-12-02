package main

import (
	"agent/core"
	"context"
	"encoding/base64"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"net/url"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"testing/iotest"
	"time"

	"github.com/coder/websocket"
	"github.com/coder/websocket/wsjson"
)

func testAPI(t *testing.T, s *sessionServer, method, path, body string, status int) *httptest.ResponseRecorder {
	t.Helper()
	request := httptest.NewRequest(method, path, strings.NewReader(body))
	recorder := httptest.NewRecorder()
	s.ServeHTTP(recorder, request)
	if recorder.Code != status {
		t.Fatalf("%s %s: got %d, want %d: %s", method, path, recorder.Code, status, recorder.Body.String())
	}
	return recorder
}

func testServer(t *testing.T, modelURL string) *sessionServer {
	t.Helper()
	s, err := newSessionServer(core.Config{
		Dir: t.TempDir(), Skills: t.TempDir(),
		Module: core.ModelConfig{BaseUrl: modelURL, Models: []string{"test-model"}},
		Env:    map[string]string{"SHARED": "initial-secret-value"},
	}, nil)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(s.Close)
	return s
}

func createTestSession(t *testing.T, s *sessionServer) string {
	t.Helper()
	response := testAPI(t, s, "POST", "/api/sessions", `{"name":"test","env":{"LOCAL":"local-secret-value"}}`, 201)
	var info sessionInfo
	if err := json.Unmarshal(response.Body.Bytes(), &info); err != nil {
		t.Fatal(err)
	}
	if info.ID == "" || info.State != "active" || info.CreatedAt.IsZero() {
		t.Fatalf("invalid session info: %+v", info)
	}
	return info.ID
}

func TestServerLifecycleAndEnvironment(t *testing.T) {
	s := testServer(t, "")
	testAPI(t, s, "GET", "/api/sessions", "", 200)
	for _, body := range []string{`{`, `null`, `{}`, `{"name":" "}`, `{"name":"x","extra":1}`, `{"name":"x"} {}`} {
		testAPI(t, s, "POST", "/api/sessions", body, 400)
	}
	id := createTestSession(t, s)
	base := "/api/sessions/" + id
	list := testAPI(t, s, "GET", "/api/sessions", "", 200)
	var entries []sessionInfo
	if err := json.Unmarshal(list.Body.Bytes(), &entries); err != nil || len(entries) != 1 || entries[0].ID != id {
		t.Fatalf("invalid list: %s, %v", list.Body.String(), err)
	}
	testAPI(t, s, "POST", base+"/resume", "", 409)
	testAPI(t, s, "GET", "/api/sessions/missing/env", "", 404)
	for _, body := range []string{`{"BAD":""}`, `{"SESSION_DIR":"x"}`, `{"BAD=KEY":"x"}`, `null`} {
		testAPI(t, s, "PATCH", base+"/env", body, 400)
	}
	testAPI(t, s, "PATCH", base+"/env", `{"SHARED":"updated-secret-value"}`, 200)
	envResult := testAPI(t, s, "GET", base+"/env", "", 200)
	var env map[string]string
	if err := json.Unmarshal(envResult.Body.Bytes(), &env); err != nil {
		t.Fatal(err)
	}
	if env["SHARED"] != "updated-secret-value" || env["LOCAL"] != "local-secret-value" || len(env) != 2 {
		t.Fatalf("unexpected env: %v", env)
	}
	history := testAPI(t, s, "GET", base+"/messages", "", 200).Body.String()
	testAPI(t, s, "PUT", base+"/files?path=kept.txt", "persisted", 204)
	testAPI(t, s, "POST", base+"/close", "", 200)
	testAPI(t, s, "POST", base+"/close", "", 200)
	testAPI(t, s, "GET", base+"/messages", "", 409)
	testAPI(t, s, "POST", base+"/resume", "", 200)
	if got := testAPI(t, s, "GET", base+"/messages", "", 200).Body.String(); got != history {
		t.Fatalf("history changed on resume: %s != %s", got, history)
	}
	if got := s.sessions[id].session.Workspace().GetEnv("SHARED"); got != "updated-secret-value" {
		t.Fatalf("resumed workspace env: %q", got)
	}
	if got := testAPI(t, s, "GET", base+"/file?path=kept.txt", "", 200).Body.String(); got != "persisted" {
		t.Fatalf("file changed on resume: %q", got)
	}
	s.Close()
	testAPI(t, s, "POST", base+"/resume", "", 503)
	testAPI(t, s, "POST", "/api/sessions", `{"name":"after close"}`, 503)
}

func TestServerDirectoryUploadPrecondition(t *testing.T) {
	s := testServer(t, "")
	base := "/api/sessions/" + createTestSession(t, s)
	reserve := func(path string, status int) {
		t.Helper()
		request := httptest.NewRequest("PUT", base+"/files?path="+url.QueryEscape(path)+"&directory=true", nil)
		request.Header.Set("If-None-Match", "*")
		result := httptest.NewRecorder()
		s.ServeHTTP(result, request)
		if result.Code != status {
			t.Fatalf("reserve %q: got %d, want %d: %s", path, result.Code, status, result.Body.String())
		}
	}
	reserve("project #1", 204)
	testAPI(t, s, "PUT", base+"/files?path="+url.QueryEscape("project #1/kept.txt"), "original", 204)
	reserve("project #1", 412)
	if got := testAPI(t, s, "GET", base+"/file?path="+url.QueryEscape("project #1/kept.txt"), "", 200).Body.String(); got != "original" {
		t.Fatalf("directory conflict changed existing contents: %q", got)
	}
	testAPI(t, s, "PUT", base+"/files?path="+url.QueryEscape("project #1")+"&directory=true", "", 204)
	reserve("nested/project", 204)
	reserve("nested/project", 412)
	testAPI(t, s, "PUT", base+"/files?path=existing.txt", "kept", 204)
	reserve("existing.txt", 412)
	if got := testAPI(t, s, "GET", base+"/file?path=existing.txt", "", 200).Body.String(); got != "kept" {
		t.Fatalf("file conflict changed existing contents: %q", got)
	}
	reserve("../outside", 400)
}

func TestServerFileCount(t *testing.T) {
	s := testServer(t, "")
	id := createTestSession(t, s)
	base := "/api/sessions/" + id
	assertCount := func(want int) {
		t.Helper()
		result := testAPI(t, s, "GET", base+"/files/count", "", 200)
		var got struct {
			Count int `json:"count"`
		}
		if err := json.Unmarshal(result.Body.Bytes(), &got); err != nil {
			t.Fatal(err)
		}
		if got.Count != want {
			t.Fatalf("file count = %d, want %d", got.Count, want)
		}
	}
	assertCount(0)
	for _, path := range []string{"root.txt", "collapsed/deep/file.txt", ".hidden/file.txt"} {
		testAPI(t, s, "PUT", base+"/files?path="+url.QueryEscape(path), "contents", 204)
	}
	testAPI(t, s, "PUT", base+"/files?path=empty&directory=true", "", 204)
	assertCount(3)
	root := s.sessions[id].session.Workspace().SessionUserDir()
	outside := t.TempDir()
	if err := os.WriteFile(filepath.Join(outside, "outside.txt"), []byte("outside"), 0600); err != nil {
		t.Fatal(err)
	}
	for name, target := range map[string]string{
		"outside-link": outside,
		"file-link":    filepath.Join(root, "root.txt"),
		"cycle-link":   root,
	} {
		if err := os.Symlink(target, filepath.Join(root, name)); err != nil {
			t.Fatal(err)
		}
	}
	assertCount(3)
	testAPI(t, s, "PATCH", base+"/files?path=collapsed", `{"name":"renamed"}`, 204)
	assertCount(3)
	testAPI(t, s, "DELETE", base+"/files?path=renamed", "", 204)
	assertCount(2)
	testAPI(t, s, "PUT", base+"/files?path=root.txt", "replacement", 204)
	assertCount(2)
	testAPI(t, s, "GET", "/api/sessions/missing/files/count", "", 404)
	if err := os.RemoveAll(filepath.Join(root, ".hidden")); err != nil {
		t.Fatal(err)
	}
	assertCount(1)
}

func TestServerUserFiles(t *testing.T) {
	s := testServer(t, "")
	id := createTestSession(t, s)
	base := "/api/sessions/" + id
	testAPI(t, s, "PUT", base+"/files?path=folder/nested/data.txt", "hello", 204)
	testAPI(t, s, "PUT", base+"/files?path=empty&directory=true", "", 204)
	result := testAPI(t, s, "GET", base+"/files?path=folder/nested", "", 200)
	if !strings.Contains(result.Body.String(), `"path":"folder/nested/data.txt"`) {
		t.Fatalf("file not listed: %s", result.Body.String())
	}
	if got := testAPI(t, s, "GET", base+"/file?path=folder/nested/data.txt", "", 200).Body.String(); got != "hello" {
		t.Fatalf("unexpected contents: %q", got)
	}
	pathResult := testAPI(t, s, "GET", base+"/path?path=folder/nested/data.txt", "", 200)
	var path map[string]string
	if err := json.Unmarshal(pathResult.Body.Bytes(), &path); err != nil {
		t.Fatal(err)
	}
	expected := filepath.Join(s.sessions[id].dir, "user", "folder", "nested", "data.txt")
	if path["path"] != expected {
		t.Fatalf("path %q != %q", path["path"], expected)
	}
	testAPI(t, s, "GET", base+"/file?path=folder", "", 400)
	testAPI(t, s, "GET", base+"/file?path=missing", "", 404)
	testAPI(t, s, "DELETE", base+"/files?path=missing", "", 404)
	for _, method := range []string{"PUT", "DELETE"} {
		testAPI(t, s, method, base+"/files?path=.", "", 400)
	}
	for _, endpoint := range []string{"/file", "/files", "/path"} {
		testAPI(t, s, "GET", base+endpoint+"?path="+url.QueryEscape("../context.db"), "", 400)
		testAPI(t, s, "GET", base+endpoint+"?path="+url.QueryEscape("/etc/passwd"), "", 400)
	}
	outside := t.TempDir()
	target := filepath.Join(outside, "secret.txt")
	if err := os.WriteFile(target, []byte("outside"), 0600); err != nil {
		t.Fatal(err)
	}
	root := s.sessions[id].session.Workspace().SessionUserDir()
	if err := os.Symlink(outside, filepath.Join(root, "escape")); err != nil {
		t.Fatal(err)
	}
	for _, request := range []struct{ method, path string }{
		{"GET", "/file?path=escape/secret.txt"},
		{"GET", "/files?path=escape"},
		{"GET", "/path?path=escape/secret.txt"},
		{"PUT", "/files?path=escape/secret.txt"},
		{"DELETE", "/files?path=escape/secret.txt"},
	} {
		recorder := httptest.NewRecorder()
		s.ServeHTTP(recorder, httptest.NewRequest(request.method, base+request.path, strings.NewReader("overwrite")))
		if recorder.Code < 400 {
			t.Fatalf("escaped root: %s %s: %d", request.method, request.path, recorder.Code)
		}
	}
	if data, err := os.ReadFile(target); err != nil || string(data) != "outside" {
		t.Fatalf("outside file changed: %q, %v", data, err)
	}
	testAPI(t, s, "DELETE", base+"/files?path=folder", "", 204)
	testAPI(t, s, "GET", base+"/files?path=folder", "", 404)
}

type modelCall struct {
	release chan struct{}
	body    string
}

func blockingModel(t *testing.T) (string, <-chan modelCall) {
	t.Helper()
	calls := make(chan modelCall, 10)
	stop := make(chan struct{})
	model := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		body, err := io.ReadAll(r.Body)
		if err != nil {
			t.Errorf("read model input: %v", err)
			return
		}
		call := modelCall{release: make(chan struct{}), body: string(body)}
		calls <- call
		select {
		case <-call.release:
		case <-stop:
		}
		writeModelReply(w)
	}))
	t.Cleanup(model.Close)
	t.Cleanup(func() { close(stop) })
	return model.URL + "/v1", calls
}

func writeModelReply(w http.ResponseWriter) {
	w.Header().Set("Content-Type", "text/event-stream")
	fmt.Fprintln(w, `data: {"id":"reply","object":"chat.completion.chunk","created":1,"model":"test-model","choices":[{"index":0,"delta":{"role":"assistant","content":"hello"},"finish_reason":null}]}`)
	fmt.Fprintln(w)
	fmt.Fprintln(w, `data: {"id":"reply","object":"chat.completion.chunk","created":1,"model":"test-model","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}`)
	fmt.Fprintln(w)
	fmt.Fprintln(w, "data: [DONE]")
	fmt.Fprintln(w)
}

func nextModelCall(t *testing.T, calls <-chan modelCall) modelCall {
	t.Helper()
	select {
	case call := <-calls:
		return call
	case <-time.After(5 * time.Second):
		t.Fatal("model was not called")
		return modelCall{}
	}
}

func connectSocket(t *testing.T, baseURL, id string) *websocket.Conn {
	t.Helper()
	return connectSessionSocket(t, baseURL, id, "ws")
}

func connectSessionSocket(t *testing.T, baseURL, id, endpoint string) *websocket.Conn {
	t.Helper()
	ctx, cancel := context.WithTimeout(t.Context(), 5*time.Second)
	defer cancel()
	conn, _, err := websocket.Dial(ctx, strings.Replace(baseURL, "http://", "ws://", 1)+"/api/sessions/"+id+"/"+endpoint, nil)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { conn.CloseNow() })
	return conn
}

func submit(t *testing.T, conn *websocket.Conn, id, input string) {
	t.Helper()
	ctx, cancel := context.WithTimeout(t.Context(), 5*time.Second)
	defer cancel()
	if err := wsjson.Write(ctx, conn, postRequest{ID: id, Input: input}); err != nil {
		t.Fatal(err)
	}
}

func nextEvent(t *testing.T, conn *websocket.Conn) socketEvent {
	t.Helper()
	ctx, cancel := context.WithTimeout(t.Context(), 5*time.Second)
	defer cancel()
	var event socketEvent
	if err := wsjson.Read(ctx, conn, &event); err != nil {
		t.Fatal(err)
	}
	return event
}

func expectEvent(t *testing.T, conn *websocket.Conn, kind, id string, status int) socketEvent {
	t.Helper()
	event := nextEvent(t, conn)
	if event.Type != kind || event.ID != id || event.Status != status {
		t.Fatalf("unexpected event: %+v (want %s, %s, %d)", event, kind, id, status)
	}
	return event
}

func finishPost(t *testing.T, conn *websocket.Conn, id string) {
	t.Helper()
	chunks := 0
	for {
		event := nextEvent(t, conn)
		if event.ID != id {
			t.Fatalf("unexpected event ID: %+v", event)
		}
		switch event.Type {
		case "chunk":
			chunks++
			if event.Chunk == nil {
				t.Fatal("missing chunk")
			}
		case "done":
			if chunks == 0 || event.Response == nil || len(event.Response.Choices) != 1 || event.Response.Choices[0].Message.Content != "hello" {
				t.Fatalf("invalid completed response: %+v", event)
			}
			return
		default:
			t.Fatalf("unexpected event: %+v", event)
		}
	}
}

func TestServerWebSocketExcludesConcurrentPosts(t *testing.T) {
	modelURL, calls := blockingModel(t)
	s := testServer(t, modelURL)
	httpServer := httptest.NewServer(s)
	t.Cleanup(httpServer.Close)
	first, second := createTestSession(t, s), createTestSession(t, s)
	testAPI(t, s, "PUT", "/api/sessions/"+first+"/files?path=readable.txt", "read during execution", 204)
	a := connectSocket(t, httpServer.URL, first)
	b := connectSocket(t, httpServer.URL, first)
	c := connectSocket(t, httpServer.URL, second)
	submit(t, a, "a1", "first input")
	expectEvent(t, a, "started", "a1", 0)
	callA := nextModelCall(t, calls)
	releaseA := sync.OnceFunc(func() { close(callA.release) })
	defer releaseA()
	submit(t, a, "a2", "must not queue on same connection")
	expectEvent(t, a, "error", "a2", 409)
	submit(t, b, "b1", "must not queue on another connection")
	expectEvent(t, b, "error", "b1", 409)
	for _, request := range []struct{ method, endpoint, body string }{
		{"DELETE", "", ""},
		{"POST", "/close", ""},
		{"POST", "/resume", ""},
		{"PATCH", "/env", `{"LOCAL":"changed-secret-value"}`},
		{"PUT", "/files?path=busy.txt", "busy"},
	} {
		testAPI(t, s, request.method, "/api/sessions/"+first+request.endpoint, request.body, 409)
	}
	for _, endpoint := range []string{"/messages", "/env", "/files", "/file?path=readable.txt", "/path?path=readable.txt"} {
		testAPI(t, s, "GET", "/api/sessions/"+first+endpoint, "", 200)
	}
	list := testAPI(t, s, "GET", "/api/sessions", "", 200)
	if !strings.Contains(list.Body.String(), `"state":"running"`) {
		t.Fatalf("running state missing: %s", list.Body.String())
	}
	submit(t, c, "c1", "independent input")
	expectEvent(t, c, "started", "c1", 0)
	callC := nextModelCall(t, calls)
	close(callC.release)
	finishPost(t, c, "c1")
	a.CloseNow()
	submit(t, b, "b2", "disconnect must not release the session")
	expectEvent(t, b, "error", "b2", 409)
	if !strings.Contains(callA.body, "first input") || strings.Contains(callC.body, "must not queue") {
		t.Fatal("incorrect model inputs")
	}
	select {
	case unexpected := <-calls:
		close(unexpected.release)
		t.Fatal("a rejected submission reached the model")
	default:
	}
	releaseA()
	entry := s.sessions[first]
	entry.gate.Lock()
	entry.gate.Unlock()
	submit(t, b, "b3", "accepted after disconnected execution finished")
	expectEvent(t, b, "started", "b3", 0)
	callB := nextModelCall(t, calls)
	close(callB.release)
	finishPost(t, b, "b3")
	history := testAPI(t, s, "GET", "/api/sessions/"+first+"/messages", "", 200).Body.String()
	if strings.Contains(history, "must not queue") || strings.Contains(history, "disconnect must not release") {
		t.Fatal("a rejected submission was saved in history")
	}
}

type zeroReader struct{}

func (zeroReader) Read(buffer []byte) (int, error) {
	clear(buffer)
	return len(buffer), nil
}

func TestServerConditionalFileUpload(t *testing.T) {
	s := testServer(t, "")
	id := createTestSession(t, s)
	base := "/api/sessions/" + id
	path := base + "/files?path=plain.txt"
	put := func(body string, want int) {
		t.Helper()
		request := httptest.NewRequest("PUT", path, strings.NewReader(body))
		request.Header.Set("If-None-Match", "*")
		result := httptest.NewRecorder()
		s.ServeHTTP(result, request)
		if result.Code != want {
			t.Fatalf("conditional upload: %d %s", result.Code, result.Body.String())
		}
	}
	put("original", 204)
	put("must not replace", 412)
	if got := testAPI(t, s, "GET", base+"/file?path=plain.txt", "", 200).Body.String(); got != "original" {
		t.Fatal("conditional upload replaced existing contents")
	}
	testAPI(t, s, "PUT", path, "confirmed replacement", 204)
	response := testAPI(t, s, "GET", base+"/file?path=plain.txt", "", 200)
	if got := response.Body.String(); got != "confirmed replacement" {
		t.Fatal("explicit overwrite did not replace file")
	}
	if response.Header().Get("Cache-Control") != "no-store" {
		t.Fatal("file reads may reuse stale content after overwrite")
	}
	path = base + "/files?path=folder"
	testAPI(t, s, "PUT", path+"&directory=true", "", 204)
	put("must not replace a directory", 412)
	entries, err := os.ReadDir(filepath.Join(s.sessions[id].dir, "user"))
	if err != nil {
		t.Fatal(err)
	}
	if len(entries) != 2 || entries[0].Name() != "folder" || entries[1].Name() != "plain.txt" {
		t.Fatalf("unexpected upload directory levels or staged files: %v", entries)
	}
}

func TestServerConditionalUploadPreservesConcurrentDestination(t *testing.T) {
	s := testServer(t, "")
	id := createTestSession(t, s)
	reader, writer := io.Pipe()
	defer reader.Close()
	defer writer.Close()
	request := httptest.NewRequest("PUT", "/api/sessions/"+id+"/files?path=race.txt", reader)
	request.Header.Set("If-None-Match", "*")
	result := httptest.NewRecorder()
	done := make(chan struct{})
	go func() {
		defer close(done)
		s.ServeHTTP(result, request)
	}()
	if _, err := writer.Write([]byte("uploaded")); err != nil {
		t.Fatal(err)
	}
	dest := filepath.Join(s.sessions[id].dir, "user", "race.txt")
	if err := os.WriteFile(dest, []byte("concurrently created"), 0600); err != nil {
		t.Fatal(err)
	}
	if err := writer.Close(); err != nil {
		t.Fatal(err)
	}
	<-done
	if result.Code != 412 {
		t.Fatalf("concurrent destination not protected: %d %s", result.Code, result.Body.String())
	}
	if got := testAPI(t, s, "GET", "/api/sessions/"+id+"/file?path=race.txt", "", 200).Body.String(); got != "concurrently created" {
		t.Fatal("concurrently created destination was replaced")
	}
	matches, err := filepath.Glob(filepath.Join(s.sessions[id].dir, "user", ".upload-*"))
	if err != nil || len(matches) != 0 {
		t.Fatalf("staged uploads not cleaned up: %v, %v", matches, err)
	}
}

func TestServerUploadsAboveFormerSizeLimit(t *testing.T) {
	for _, knownLength := range []bool{false, true} {
		t.Run(fmt.Sprintf("known-length=%t", knownLength), func(t *testing.T) {
			s := testServer(t, "")
			id := createTestSession(t, s)
			path := "/api/sessions/" + id + "/files?path=large.bin"
			testAPI(t, s, "PUT", path, "original", 204)
			const size = 65<<20 + 7
			request := httptest.NewRequest("PUT", path, io.LimitReader(zeroReader{}, size))
			if knownLength {
				request.ContentLength = size
			}
			result := httptest.NewRecorder()
			s.ServeHTTP(result, request)
			if result.Code != 204 {
				t.Fatalf("large upload rejected: %d %s", result.Code, result.Body.String())
			}
			info, err := os.Stat(filepath.Join(s.sessions[id].dir, "user", "large.bin"))
			if err != nil {
				t.Fatal(err)
			}
			if info.Size() != size {
				t.Fatalf("uploaded size: got %d, want %d", info.Size(), size)
			}
			matches, err := filepath.Glob(filepath.Join(s.sessions[id].dir, "user", ".upload-*"))
			if err != nil || len(matches) != 0 {
				t.Fatalf("staged uploads not cleaned up: %v, %v", matches, err)
			}
		})
	}
}

func TestServerInterruptedUploadPreservesExistingFile(t *testing.T) {
	s := testServer(t, "")
	id := createTestSession(t, s)
	path := "/api/sessions/" + id + "/files?path=kept.bin"
	testAPI(t, s, "PUT", path, "original", 204)
	body := io.MultiReader(strings.NewReader("partial"), iotest.ErrReader(io.ErrUnexpectedEOF))
	request := httptest.NewRequest("PUT", path, body)
	result := httptest.NewRecorder()
	s.ServeHTTP(result, request)
	if result.Code != 500 {
		t.Fatalf("interrupted upload error missing: %d %s", result.Code, result.Body.String())
	}
	if got := testAPI(t, s, "GET", "/api/sessions/"+id+"/file?path=kept.bin", "", 200).Body.String(); got != "original" {
		t.Fatal("interrupted upload replaced existing contents")
	}
	matches, err := filepath.Glob(filepath.Join(s.sessions[id].dir, "user", ".upload-*"))
	if err != nil || len(matches) != 0 {
		t.Fatalf("staged uploads not cleaned up: %v, %v", matches, err)
	}
}

func TestServerWebSocketCompletionHistoryAndResume(t *testing.T) {
	model := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) { writeModelReply(w) }))
	defer model.Close()
	s := testServer(t, model.URL+"/v1")
	httpServer := httptest.NewServer(s)
	defer httpServer.Close()
	id := createTestSession(t, s)
	conn := connectSocket(t, httpServer.URL, id)
	ctx, cancel := context.WithTimeout(t.Context(), 5*time.Second)
	defer cancel()
	if err := wsjson.Write(ctx, conn, postRequest{ID: "bad", Input: "x", Model: "unknown"}); err != nil {
		t.Fatal(err)
	}
	expectEvent(t, conn, "error", "bad", 400)
	submit(t, conn, "empty", " ")
	expectEvent(t, conn, "error", "", 400)
	for _, requestID := range []string{"one", "two"} {
		submit(t, conn, requestID, "accepted "+requestID)
		expectEvent(t, conn, "started", requestID, 0)
		finishPost(t, conn, requestID)
	}
	base := "/api/sessions/" + id
	history := testAPI(t, s, "GET", base+"/messages", "", 200).Body.String()
	if !strings.Contains(history, "accepted one") || !strings.Contains(history, "accepted two") {
		t.Fatalf("missing accepted history: %s", history)
	}
	testAPI(t, s, "POST", base+"/close", "", 200)
	submit(t, conn, "closed", "not accepted")
	expectEvent(t, conn, "error", "closed", 409)
	testAPI(t, s, "POST", base+"/resume", "", 200)
	if got := testAPI(t, s, "GET", base+"/messages", "", 200).Body.String(); got != history {
		t.Fatal("conversation history was not preserved")
	}
	submit(t, conn, "resumed", "after resume")
	expectEvent(t, conn, "started", "resumed", 0)
	finishPost(t, conn, "resumed")
}

func TestServerWebSocketAcceptsImageOnlyMessage(t *testing.T) {
	png, err := base64.StdEncoding.DecodeString("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+/l9sAAAAASUVORK5CYII=")
	if err != nil {
		t.Fatal(err)
	}
	model := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		var request struct {
			Messages []struct {
				Content json.RawMessage `json:"content"`
			} `json:"messages"`
		}
		if err := json.NewDecoder(r.Body).Decode(&request); err != nil {
			t.Errorf("decode model request: %v", err)
			http.Error(w, "invalid request", http.StatusBadRequest)
			return
		}
		var parts []struct {
			Type     string `json:"type"`
			ImageURL struct {
				URL string `json:"url"`
			} `json:"image_url"`
		}
		if len(request.Messages) == 0 || json.Unmarshal(request.Messages[len(request.Messages)-1].Content, &parts) != nil ||
			len(parts) != 2 || parts[1].Type != "image_url" ||
			!strings.HasPrefix(parts[1].ImageURL.URL, "data:image/png;base64,") {
			t.Errorf("image-only request missing model image input")
			http.Error(w, "image missing", http.StatusBadRequest)
			return
		}
		writeModelReply(w)
	}))
	defer model.Close()

	s, err := newSessionServer(core.Config{
		Dir: t.TempDir(), Skills: t.TempDir(),
		Module: core.ModelConfig{BaseUrl: model.URL, Models: []string{"test-model"}, IsChatModel: true},
	}, nil)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(s.Close)
	httpServer := httptest.NewServer(s)
	t.Cleanup(httpServer.Close)
	id := createTestSession(t, s)
	base := "/api/sessions/" + id
	testAPI(t, s, "PUT", base+"/files?path=pasted.png", string(png), 204)
	conn := connectSocket(t, httpServer.URL, id)
	ctx, cancel := context.WithTimeout(t.Context(), 5*time.Second)
	defer cancel()
	if err := wsjson.Write(ctx, conn, postRequest{ID: "image-only", Attachments: []string{"pasted.png"}}); err != nil {
		t.Fatal(err)
	}
	expectEvent(t, conn, "started", "image-only", 0)
	finishPost(t, conn, "image-only")
	history := testAPI(t, s, "GET", base+"/messages", "", 200).Body.String()
	if strings.Contains(history, "data:image/") || !strings.Contains(history, "pasted.png") {
		t.Fatalf("image-only history should retain the reference, not inline image bytes: %s", history)
	}
}

func TestServerStopCancelsRunningModelRequest(t *testing.T) {
	started := make(chan struct{}, 1)
	release := make(chan struct{})
	var releaseOnce sync.Once
	defer releaseOnce.Do(func() { close(release) })
	serverDone := make(chan struct{}, 1)
	var requests atomic.Int32
	model := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if requests.Add(1) == 1 {
			started <- struct{}{}
			select {
			case <-r.Context().Done():
			case <-release:
			}
			serverDone <- struct{}{}
			return
		}
		writeModelReply(w)
	}))
	defer model.Close()

	s, err := newSessionServer(core.Config{
		Dir: t.TempDir(), Skills: t.TempDir(),
		Module: core.ModelConfig{BaseUrl: model.URL, Models: []string{"test-model"}, IsChatModel: true},
	}, nil)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(s.Close)
	httpServer := httptest.NewServer(s)
	t.Cleanup(httpServer.Close)
	id := createTestSession(t, s)
	conn := connectSocket(t, httpServer.URL, id)
	submit(t, conn, "cancel-me", "this request should stop")
	expectEvent(t, conn, "started", "cancel-me", 0)
	select {
	case <-started:
	case <-time.After(5 * time.Second):
		t.Fatal("model request did not start")
	}
	testAPI(t, s, "POST", "/api/sessions/"+id+"/stop", "", http.StatusAccepted)
	event := nextEvent(t, conn)
	if event.Type != "stopped" || event.ID != "cancel-me" {
		t.Fatalf("unexpected stop event: %+v", event)
	}
	releaseOnce.Do(func() { close(release) })
	select {
	case <-serverDone:
	case <-time.After(5 * time.Second):
		t.Fatal("model test server did not release its cancelled request")
	}
	if got := testAPI(t, s, "GET", "/api/sessions", "", http.StatusOK).Body.String(); !strings.Contains(got, `"state":"active"`) {
		t.Fatalf("session did not return to active state: %s", got)
	}
	submit(t, conn, "after-stop", "continue after stopping")
	expectEvent(t, conn, "started", "after-stop", 0)
	finishPost(t, conn, "after-stop")
}

func TestServerModelErrorReleasesSession(t *testing.T) {
	var fail atomic.Bool
	fail.Store(true)
	model := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if fail.Load() {
			// A 400 avoids the model client's automatic retries.
			w.WriteHeader(400)
			fmt.Fprintln(w, `{"error":{"message":"model unavailable"}}`)
			return
		}
		writeModelReply(w)
	}))
	defer model.Close()
	s := testServer(t, model.URL+"/v1")
	httpServer := httptest.NewServer(s)
	defer httpServer.Close()
	id := createTestSession(t, s)
	conn := connectSocket(t, httpServer.URL, id)
	submit(t, conn, "failed", "fail")
	expectEvent(t, conn, "started", "failed", 0)
	event := expectEvent(t, conn, "error", "failed", 500)
	if event.Error == "" {
		t.Fatal("missing model error")
	}
	fail.Store(false)
	submit(t, conn, "retry", "retry")
	expectEvent(t, conn, "started", "retry", 0)
	finishPost(t, conn, "retry")
}

func TestServerConcurrentSubmissionOnlyOneAccepted(t *testing.T) {
	modelURL, calls := blockingModel(t)
	s := testServer(t, modelURL)
	httpServer := httptest.NewServer(s)
	t.Cleanup(httpServer.Close)
	id := createTestSession(t, s)
	const clients = 8
	connections := make([]*websocket.Conn, clients)
	for i := range connections {
		connections[i] = connectSocket(t, httpServer.URL, id)
	}
	start := make(chan struct{})
	var wg sync.WaitGroup
	errs := make(chan error, clients)
	for i, conn := range connections {
		wg.Add(1)
		go func() {
			defer wg.Done()
			<-start
			ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
			defer cancel()
			errs <- wsjson.Write(ctx, conn, postRequest{ID: fmt.Sprint(i), Input: "competing input"})
		}()
	}
	close(start)
	wg.Wait()
	for range clients {
		if err := <-errs; err != nil {
			t.Fatal(err)
		}
	}
	call := nextModelCall(t, calls)
	defer close(call.release)
	started, rejected := 0, 0
	for _, conn := range connections {
		event := nextEvent(t, conn)
		switch {
		case event.Type == "started":
			started++
		case event.Type == "error" && event.Status == 409:
			rejected++
		default:
			t.Fatalf("unexpected event: %+v", event)
		}
	}
	if started != 1 || rejected != clients-1 {
		t.Fatalf("started=%d rejected=%d", started, rejected)
	}
}

func TestServerCloseWaitsForExecution(t *testing.T) {
	modelURL, calls := blockingModel(t)
	s := testServer(t, modelURL)
	httpServer := httptest.NewServer(s)
	t.Cleanup(httpServer.Close)
	id := createTestSession(t, s)
	conn := connectSocket(t, httpServer.URL, id)
	submit(t, conn, "running", "finish before shutdown")
	expectEvent(t, conn, "started", "running", 0)
	call := nextModelCall(t, calls)
	release := sync.OnceFunc(func() { close(call.release) })
	defer release()
	finished := make(chan struct{})
	go func() {
		s.Close()
		close(finished)
	}()
	ctx, cancel := context.WithTimeout(t.Context(), 5*time.Second)
	defer cancel()
	if _, _, err := conn.Read(ctx); err == nil {
		t.Fatal("shutdown should close the WebSocket")
	}
	select {
	case <-finished:
		t.Fatal("shutdown released an executing core session")
	default:
	}
	testAPI(t, s, "POST", "/api/sessions/"+id+"/close", "", 503)
	release()
	select {
	case <-finished:
	case <-time.After(5 * time.Second):
		t.Fatal("shutdown did not finish after execution completed")
	}
	if s.sessions[id].info().State != "closed" {
		t.Fatal("shutdown did not close the session")
	}
}
