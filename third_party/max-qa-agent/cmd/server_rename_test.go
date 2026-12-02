//go:build darwin || linux

package main

import (
	"encoding/json"
	"errors"
	"net/http/httptest"
	"net/url"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestServerRenamesFilesAndDirectories(t *testing.T) {
	s := testServer(t, "")
	base := "/api/sessions/" + createTestSession(t, s)
	rename := func(path, name string, status int) {
		t.Helper()
		body, err := json.Marshal(map[string]string{"name": name})
		if err != nil {
			t.Fatal(err)
		}
		testAPI(t, s, "PATCH", base+"/files?path="+url.QueryEscape(path), string(body), status)
	}
	testAPI(t, s, "PUT", base+"/files?path=folder/nested/original.txt", "kept bytes", 204)
	testAPI(t, s, "PUT", base+"/files?path=folder-neighbor/keep.txt", "neighbor", 204)
	rename("folder/nested/original.txt", "中文 #1.md", 204)
	testAPI(t, s, "GET", base+"/file?path=folder/nested/original.txt", "", 404)
	rename("folder", "renamed", 204)
	if got := testAPI(t, s, "GET", base+"/file?path="+url.QueryEscape("renamed/nested/中文 #1.md"), "", 200).Body.String(); got != "kept bytes" {
		t.Fatalf("rename changed bytes: %q", got)
	}
	testAPI(t, s, "GET", base+"/files?path=folder", "", 404)
	testAPI(t, s, "GET", base+"/file?path=folder-neighbor/keep.txt", "", 200)
	rename("renamed", "renamed", 204)
	testAPI(t, s, "PUT", base+"/files?path=occupied&directory=true", "", 204)
	rename("renamed", "occupied", 409)
	testAPI(t, s, "PUT", base+"/files?path=existing.txt", "do not replace", 204)
	rename("renamed", "existing.txt", 409)
	testAPI(t, s, "GET", base+"/files?path=renamed", "", 200)
	if got := testAPI(t, s, "GET", base+"/file?path=existing.txt", "", 200).Body.String(); got != "do not replace" {
		t.Fatalf("conflicting destination changed: %q", got)
	}
	for _, name := range []string{"", " ", ".", "..", "../escape", "/absolute", "sub/file", `sub\file`, "bad\x00name"} {
		rename("renamed", name, 400)
	}
	rename(".", "workspace", 400)
	rename("../outside", "new", 400)
	rename("missing", "new", 404)
}

func TestServerRenameDoesNotFollowEscapingSymlinks(t *testing.T) {
	s := testServer(t, "")
	id := createTestSession(t, s)
	base := "/api/sessions/" + id
	outside := t.TempDir()
	target := filepath.Join(outside, "kept.txt")
	if err := os.WriteFile(target, []byte("outside"), 0600); err != nil {
		t.Fatal(err)
	}
	root := s.sessions[id].session.Workspace().SessionUserDir()
	if err := os.Symlink(outside, filepath.Join(root, "escape")); err != nil {
		t.Fatal(err)
	}
	recorder := httptest.NewRecorder()
	s.ServeHTTP(recorder, httptest.NewRequest("PATCH", base+"/files?path=escape/kept.txt", strings.NewReader(`{"name":"moved.txt"}`)))
	if recorder.Code < 400 {
		t.Fatal("rename followed an escaping parent")
	}
	testAPI(t, s, "PATCH", base+"/files?path=escape", `{"name":"renamed-link"}`, 204)
	if data, err := os.ReadFile(target); err != nil || string(data) != "outside" {
		t.Fatalf("symlink target changed: %q, %v", data, err)
	}
}

func TestServerRenameRejectedWhileBusy(t *testing.T) {
	s := testServer(t, "")
	id := createTestSession(t, s)
	base := "/api/sessions/" + id
	testAPI(t, s, "PUT", base+"/files?path=kept.txt", "kept", 204)
	s.sessions[id].gate.Lock()
	defer s.sessions[id].gate.Unlock()
	testAPI(t, s, "PATCH", base+"/files?path=kept.txt", `{"name":"moved.txt"}`, 409)
	testAPI(t, s, "GET", base+"/file?path=kept.txt", "", 200)
}

func TestRenameEntryNeverOverwritesConcurrentDestination(t *testing.T) {
	dir := t.TempDir()
	for _, name := range []string{"first", "second"} {
		if err := os.WriteFile(filepath.Join(dir, name), []byte(name), 0600); err != nil {
			t.Fatal(err)
		}
	}
	directory, err := os.Open(dir)
	if err != nil {
		t.Fatal(err)
	}
	defer directory.Close()
	start := make(chan struct{})
	results := make(chan error, 2)
	for _, name := range []string{"first", "second"} {
		go func() {
			<-start
			results <- renameFileEntry(directory, name, "destination")
		}()
	}
	close(start)
	succeeded, conflicted := 0, 0
	for range 2 {
		if err := <-results; err == nil {
			succeeded++
		} else if errors.Is(err, os.ErrExist) {
			conflicted++
		} else {
			t.Fatal(err)
		}
	}
	if succeeded != 1 || conflicted != 1 {
		t.Fatalf("rename results: %d succeeded, %d conflicted", succeeded, conflicted)
	}
	data, err := os.ReadFile(filepath.Join(dir, "destination"))
	if err != nil || (string(data) != "first" && string(data) != "second") {
		t.Fatalf("unexpected destination: %q, %v", data, err)
	}
}
