package main

import (
	"context"
	"encoding/json"
	"errors"
	"net/http/httptest"
	"os"
	"path/filepath"
	"testing"
	"time"
)

func TestServerDeletesSessionPermanently(t *testing.T) {
	for _, closed := range []bool{false, true} {
		name := "active"
		if closed {
			name = "closed"
		}
		t.Run(name, func(t *testing.T) {
			s := testServer(t, "")
			id, keptID := createTestSession(t, s), createTestSession(t, s)
			entry := s.sessions[id]
			base := "/api/sessions/" + id
			testAPI(t, s, "PUT", base+"/files?path=nested/removed.txt", "removed", 204)
			outside := filepath.Join(t.TempDir(), "keep.txt")
			if err := os.WriteFile(outside, []byte("keep"), 0600); err != nil {
				t.Fatal(err)
			}
			if err := os.Symlink(filepath.Dir(outside), filepath.Join(entry.dir, "user", "outside")); err != nil {
				t.Fatal(err)
			}
			if closed {
				testAPI(t, s, "POST", base+"/close", "", 200)
			}
			server := httptest.NewServer(s)
			defer server.Close()
			socket := connectSocket(t, server.URL, id)
			testAPI(t, s, "DELETE", base, "", 204)
			ctx, cancel := context.WithTimeout(context.Background(), 2*time.Second)
			defer cancel()
			if _, _, err := socket.Read(ctx); err == nil || errors.Is(err, context.DeadlineExceeded) {
				t.Fatalf("deleted session socket was not closed promptly: %v", err)
			}
			if _, err := os.Stat(entry.dir); !errors.Is(err, os.ErrNotExist) {
				t.Fatalf("session storage remains: %v", err)
			}
			if data, err := os.ReadFile(outside); err != nil || string(data) != "keep" {
				t.Fatalf("deletion affected symlink target: %q, %v", data, err)
			}
			if entry.session != nil || entry.state.Load() != "deleted" {
				t.Fatal("deleted live session was not released")
			}
			testAPI(t, s, "DELETE", base, "", 404)
			testAPI(t, s, "POST", base+"/resume", "", 404)
			testAPI(t, s, "GET", base+"/messages", "", 404)
			testAPI(t, s, "POST", "/api/workspace/open", `{"id":"`+id+`"}`, 404)
			testAPI(t, s, "GET", "/api/sessions/"+keptID+"/messages", "", 200)
			s.Close()
			restored, err := newSessionServer(s.config, nil)
			if err != nil {
				t.Fatal(err)
			}
			defer restored.Close()
			var sessions []sessionInfo
			result := testAPI(t, restored, "GET", "/api/sessions", "", 200)
			if err := json.Unmarshal(result.Body.Bytes(), &sessions); err != nil || len(sessions) != 1 || sessions[0].ID != keptID {
				t.Fatalf("deleted session returned after restart: %s (%v)", result.Body.String(), err)
			}
		})
	}
}

func TestServerDeleteRejectsUnsafeStoragePath(t *testing.T) {
	s := testServer(t, "")
	id := createTestSession(t, s)
	entry := s.sessions[id]
	original := entry.dir
	defer func() { entry.dir = original }()
	for _, path := range []string{s.config.Dir, filepath.Dir(s.config.Dir), t.TempDir()} {
		entry.dir = path
		testAPI(t, s, "DELETE", "/api/sessions/"+id, "", 500)
		if entry.session == nil {
			t.Fatal("invalid deletion closed the session")
		}
		if _, err := os.Stat(path); err != nil {
			t.Fatalf("invalid deletion affected storage: %v", err)
		}
	}
}
