package main

import (
	"agent/core"
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"os"
	"path/filepath"
	"strings"
	"time"

	"github.com/google/uuid"
)

func (s *sessionServer) newEntry(name string, env map[string]string) (*serverSession, error) {
	dir, err := os.MkdirTemp(s.config.Dir, "session_")
	if err != nil {
		return nil, err
	}
	entry := &serverSession{
		id: uuid.NewString(), name: name, createdAt: time.Now().UTC(), dir: dir, env: env,
	}
	entry.session = core.NewSession(dir, s.config, s.hook, env)
	if err := entry.save(env); err != nil {
		entry.session.Close()
		return nil, err
	}
	entry.state.Store("active")
	s.sessions[entry.id] = entry
	return entry, nil
}

func (s *sessionServer) openWorkspace(w http.ResponseWriter, r *http.Request) {
	var request struct {
		ID string `json:"id"`
	}
	if !decodeBody(w, r, &request) {
		return
	}
	if request.ID == "" {
		apiError(w, http.StatusBadRequest, "select a session before opening the workspace")
		return
	}
	s.mu.RLock()
	entry, closing := s.sessions[request.ID], s.closing
	s.mu.RUnlock()
	if closing {
		apiError(w, http.StatusServiceUnavailable, "server is closing")
		return
	}
	if entry == nil {
		apiError(w, http.StatusNotFound, "session not found")
		return
	}
	if entry.gate.TryLock() {
		func() {
			defer entry.gate.Unlock()
			entry.lifetime.Lock()
			defer entry.lifetime.Unlock()
			if entry.state.Load() == "deleted" {
				return
			}
			if entry.session == nil {
				entry.session = core.ResumeSession(entry.dir, s.currentConfig(), s.hook, entry.env)
				entry.state.Store("active")
			}
		}()
	} else if entry.info().State == "closed" {
		apiError(w, http.StatusConflict, "session is busy; try opening it again")
		return
	}
	if entry.state.Load() == "deleted" {
		apiError(w, http.StatusNotFound, "session not found")
		return
	}
	models := s.catalog.List(r.Context())
	if len(models) == 0 {
		models = s.currentConfig().Module.Models
	}
	apiJSON(w, http.StatusOK, struct {
		Session sessionInfo `json:"session"`
		Models  []string    `json:"models"`
	}{entry.info(), models})
}

func preparePost(entry *serverSession, request *postRequest) error {
	if request.CurrentFile == "" && len(request.Attachments) == 0 && len(request.Environment) == 0 {
		return nil
	}
	if len(request.Attachments)+len(request.Environment) > 20 {
		return errors.New("at most 20 file, directory or environment references are allowed")
	}
	root, err := os.OpenRoot(filepath.Join(entry.dir, "user"))
	if err != nil {
		return fmt.Errorf("open context directory: %w", err)
	}
	defer root.Close()
	validate := func(name string, allowDirectory bool) (string, error) {
		if !filepath.IsLocal(name) || strings.ContainsRune(name, 0) {
			return "", errors.New("context file must be relative to the user directory")
		}
		info, err := root.Stat(name)
		if err != nil {
			return "", fmt.Errorf("context file %q: %w", name, err)
		}
		if !info.Mode().IsRegular() && !(allowDirectory && info.IsDir()) {
			return "", fmt.Errorf("invalid context file or directory: %q", name)
		}
		path := core.SESSION_USER_DIR
		if cleaned := filepath.Clean(name); cleaned != "." {
			path += "/" + filepath.ToSlash(cleaned)
		}
		if info.IsDir() {
			path += "/"
		}
		return path, nil
	}
	var current string
	if request.CurrentFile != "" {
		current, err = validate(request.CurrentFile, false)
		if err != nil {
			return err
		}
	}
	attachments := make([]string, 0, len(request.Attachments))
	for _, path := range request.Attachments {
		name, err := validate(path, true)
		if err != nil {
			return err
		}
		attachments = append(attachments, name)
	}
	environment := make([]string, 0, len(request.Environment))
	for _, name := range request.Environment {
		if _, ok := entry.env[name]; !ok {
			return fmt.Errorf("unknown environment variable %q", name)
		}
		environment = append(environment, "${"+name+"}")
	}
	context, err := json.Marshal(struct {
		CurrentFile string   `json:"currentFile,omitempty"`
		Attachments []string `json:"attachments,omitempty"`
		Environment []string `json:"environment,omitempty"`
	}{current, attachments, environment})
	if err != nil {
		return err
	}
	request.Input += "\n\n<workspace-context>\n" + string(context) +
		"\n</workspace-context>"
	return nil
}

func (s *sessionServer) previewFile(w http.ResponseWriter, r *http.Request, entry *serverSession) {
	name := r.PathValue("path")
	if !filepath.IsLocal(name) || strings.ContainsRune(name, 0) {
		apiError(w, http.StatusBadRequest, "invalid preview path")
		return
	}
	root := openUserRoot(w, entry)
	if root == nil {
		return
	}
	defer root.Close()
	file, err := root.Open(name)
	if err != nil {
		fileError(w, err)
		return
	}
	defer file.Close()
	info, err := file.Stat()
	if err != nil {
		fileError(w, err)
		return
	}
	if !info.Mode().IsRegular() {
		apiError(w, http.StatusBadRequest, "preview path must be a regular file")
		return
	}
	w.Header().Set("Cache-Control", "no-cache")
	w.Header().Set("X-Content-Type-Options", "nosniff")
	w.Header().Set("Content-Security-Policy", "sandbox; default-src 'self' data:; script-src 'none'; style-src 'self' 'unsafe-inline'; frame-src 'none'; form-action 'none'; base-uri 'none'")
	http.ServeContent(w, r, info.Name(), info.ModTime(), file)
}
