package main

import (
	"encoding/json"
	"errors"
	"fmt"
	"log"
	"net/http"
	"os"
	"path/filepath"
	"strings"
	"time"

	"github.com/coder/websocket"
	"github.com/google/uuid"
)

const sessionMetadataFile = "server-session.json"

func (s *sessionServer) deleteSession(w http.ResponseWriter, r *http.Request, entry *serverSession) {
	name, err := filepath.Rel(s.config.Dir, entry.dir)
	if err != nil || !filepath.IsLocal(name) || filepath.Base(name) != name || !strings.HasPrefix(name, "session_") {
		apiError(w, http.StatusInternalServerError, "invalid session storage path")
		return
	}
	root, err := os.OpenRoot(s.config.Dir)
	if err != nil {
		fileError(w, err)
		return
	}
	defer root.Close()
	info, err := root.Lstat(name)
	if err != nil {
		fileError(w, err)
		return
	}
	if !info.IsDir() {
		apiError(w, http.StatusInternalServerError, "session storage path must be a directory")
		return
	}
	if entry.session != nil {
		entry.session.Close()
		entry.session = nil
		entry.state.Store("closed")
	}
	// Commit deletion by moving outside the startup loader's session_ namespace.
	deletedName := ".deleted-session-" + uuid.NewString()
	if err := root.Rename(name, deletedName); err != nil {
		fileError(w, err)
		return
	}
	s.mu.Lock()
	entry.state.Store("deleted")
	delete(s.sessions, entry.id)
	var sockets []*websocket.Conn
	for conn, id := range s.sockets {
		if id == entry.id {
			sockets = append(sockets, conn)
		}
	}
	s.mu.Unlock()
	for _, conn := range sockets {
		conn.CloseNow()
	}
	if err := root.RemoveAll(deletedName); err != nil {
		log.Printf("clean up deleted session %s (%s): %v", entry.id, deletedName, err)
		apiError(w, http.StatusInternalServerError, "session deleted, but stored data cleanup failed")
		return
	}
	w.WriteHeader(http.StatusNoContent)
}

type storedSession struct {
	ID        string            `json:"id"`
	Name      string            `json:"name"`
	CreatedAt time.Time         `json:"createdAt"`
	Env       map[string]string `json:"env"`
}

func (entry *serverSession) save(env map[string]string) error {
	data, err := json.Marshal(storedSession{entry.id, entry.name, entry.createdAt, env})
	if err != nil {
		return err
	}
	temp, err := os.CreateTemp(entry.dir, ".server-session-*")
	if err != nil {
		return err
	}
	defer func() {
		if err := os.Remove(temp.Name()); err != nil && !errors.Is(err, os.ErrNotExist) {
			log.Printf("remove staged session metadata: %v", err)
		}
	}()
	_, writeErr := temp.Write(data)
	syncErr := temp.Sync()
	closeErr := temp.Close()
	if err := errors.Join(writeErr, syncErr, closeErr); err != nil {
		return err
	}
	return os.Rename(temp.Name(), filepath.Join(entry.dir, sessionMetadataFile))
}

func (s *sessionServer) loadSessions() error {
	root, err := os.OpenRoot(s.config.Dir)
	if err != nil {
		return err
	}
	defer root.Close()
	dirs, err := os.ReadDir(s.config.Dir)
	if err != nil {
		return err
	}
	for _, dir := range dirs {
		if !dir.IsDir() || !strings.HasPrefix(dir.Name(), "session_") {
			continue
		}
		path := filepath.Join(dir.Name(), sessionMetadataFile)
		data, err := root.ReadFile(path)
		if errors.Is(err, os.ErrNotExist) {
			continue
		}
		if err != nil {
			return fmt.Errorf("load session metadata %s: %w", path, err)
		}
		var metadata storedSession
		if err := json.Unmarshal(data, &metadata); err != nil {
			return fmt.Errorf("decode session metadata %s: %w", path, err)
		}
		if _, err := uuid.Parse(metadata.ID); err != nil || strings.TrimSpace(metadata.Name) == "" || metadata.CreatedAt.IsZero() || metadata.Env == nil {
			return fmt.Errorf("invalid session metadata %s", path)
		}
		if err := validateEnv(metadata.Env); err != nil {
			return fmt.Errorf("invalid session metadata %s: %w", path, err)
		}
		if _, exists := s.sessions[metadata.ID]; exists {
			return fmt.Errorf("duplicate session ID in %s", path)
		}
		entry := &serverSession{
			id: metadata.ID, name: metadata.Name, createdAt: metadata.CreatedAt,
			dir: filepath.Join(s.config.Dir, dir.Name()), env: metadata.Env,
		}
		entry.state.Store("closed")
		s.sessions[entry.id] = entry
	}
	return nil
}
