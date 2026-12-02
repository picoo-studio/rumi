package main

import (
	"errors"
	"fmt"
	"io/fs"
	"log"
	"net/http"
	"os"
	"path/filepath"

	"github.com/fsnotify/fsnotify"
)

func watchDirectories(watcher *fsnotify.Watcher, root string) error {
	return filepath.WalkDir(root, func(path string, entry fs.DirEntry, err error) error {
		if err != nil {
			if errors.Is(err, os.ErrNotExist) {
				return nil
			}
			return err
		}
		if !entry.IsDir() {
			return nil
		}
		if err := watcher.Add(path); err != nil && !errors.Is(err, os.ErrNotExist) {
			return err
		}
		return nil
	})
}

func (s *sessionServer) fileEvents(w http.ResponseWriter, r *http.Request) {
	s.mu.RLock()
	entry, closing := s.sessions[r.PathValue("id")], s.closing
	s.mu.RUnlock()
	if closing {
		apiError(w, http.StatusServiceUnavailable, "server is closing")
		return
	}
	if entry == nil {
		apiError(w, http.StatusNotFound, "session not found")
		return
	}
	root := filepath.Join(entry.dir, "user")
	info, err := os.Lstat(root)
	if err != nil {
		fileError(w, err)
		return
	}
	if !info.IsDir() {
		apiError(w, http.StatusBadRequest, "session user path must be a directory")
		return
	}
	watcher, err := fsnotify.NewWatcher()
	if err != nil {
		fileError(w, err)
		return
	}
	defer watcher.Close()
	if err := watchDirectories(watcher, root); err != nil {
		fileError(w, err)
		return
	}
	conn := s.acceptSocket(w, r)
	if conn == nil {
		return
	}
	defer s.releaseSocket(conn)
	ctx := conn.CloseRead(r.Context())
	notify := func(event socketEvent) bool {
		if err := sendEvent(conn, event); err != nil {
			log.Printf("send file event for session %s: %v", entry.id, err)
			return false
		}
		return true
	}
	fail := func(err error) {
		log.Printf("watch session %s: %v", entry.id, err)
		notify(socketEvent{Type: "error", Status: 500, Error: err.Error()})
	}
	if !notify(socketEvent{Type: "ready"}) {
		return
	}
	for {
		select {
		case <-ctx.Done():
			return
		case err, ok := <-watcher.Errors:
			if ok {
				fail(err)
			} else {
				fail(errors.New("file watcher error channel closed"))
			}
			return
		case event, ok := <-watcher.Events:
			if !ok {
				fail(errors.New("file watcher event channel closed"))
				return
			}
			name, err := filepath.Rel(root, event.Name)
			if err != nil || !filepath.IsLocal(name) {
				fail(fmt.Errorf("file watcher returned a path outside the user directory"))
				return
			}
			if name == "." && event.Has(fsnotify.Remove|fsnotify.Rename) {
				fail(errors.New("session user directory was removed or moved; reconnect after it is restored"))
				return
			}
			if event.Has(fsnotify.Create) {
				if err := watchDirectories(watcher, event.Name); err != nil {
					fail(err)
					return
				}
			}
			if !notify(socketEvent{Type: "files_changed", Path: filepath.ToSlash(name), Operation: event.Op.String()}) {
				return
			}
		}
	}
}
