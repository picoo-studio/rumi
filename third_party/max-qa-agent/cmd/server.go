package main

import (
	gui "agent"
	"agent/core"
	"agent/dev/logviewer"
	"context"
	"crypto/sha256"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"io/fs"
	"log"
	"net/http"
	"os"
	"path/filepath"
	"sort"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	"github.com/coder/websocket"
	"github.com/coder/websocket/wsjson"
	"github.com/google/uuid"
)

const maxJSONBody = 1 << 20

type serverSession struct {
	id          string
	name        string
	createdAt   time.Time
	dir         string
	env         map[string]string
	session     *core.Session
	gate        sync.Mutex
	lifetime    sync.RWMutex
	execution   sync.Mutex
	cancel      context.CancelFunc
	executionID string
	state       atomic.Value
}

type sessionInfo struct {
	ID        string    `json:"id"`
	Name      string    `json:"name"`
	CreatedAt time.Time `json:"createdAt"`
	State     string    `json:"state"`
}

func (s *serverSession) info() sessionInfo {
	return sessionInfo{s.id, s.name, s.createdAt, s.state.Load().(string)}
}

type sessionServer struct {
	config     core.Config
	configPath string
	hook       core.BuilderHook
	mux        *http.ServeMux
	mu         sync.RWMutex
	sessions   map[string]*serverSession
	sockets    map[*websocket.Conn]string
	catalog    *modelCatalog
	closing    bool
}

func cloneConfig(cfg core.Config) core.Config {
	out := cfg
	out.Module.Models = append([]string(nil), cfg.Module.Models...)
	out.Module.NonStreamModels = append([]string(nil), cfg.Module.NonStreamModels...)
	out.Module.ModelExclude = append([]string(nil), cfg.Module.ModelExclude...)
	out.ReadOnlyDirs = append([]string(nil), cfg.ReadOnlyDirs...)
	out.Env = cloneEnv(cfg.Env)
	if cfg.LocalMcp != nil {
		out.LocalMcp = make(map[string]core.LocalMCPConfig, len(cfg.LocalMcp))
		for k, v := range cfg.LocalMcp {
			v.Args = append([]string(nil), v.Args...)
			out.LocalMcp[k] = v
		}
	}
	if cfg.RemoteMcp != nil {
		out.RemoteMcp = make(map[string]core.RemoteMCPConfig, len(cfg.RemoteMcp))
		for k, v := range cfg.RemoteMcp {
			if v.Headers != nil {
				v.Headers = cloneEnv(v.Headers)
			}
			out.RemoteMcp[k] = v
		}
	}
	return out
}

func (s *sessionServer) currentConfig() core.Config {
	s.mu.RLock()
	defer s.mu.RUnlock()
	return cloneConfig(s.config)
}

func newSessionServer(config core.Config, hook core.BuilderHook) (*sessionServer, error) {
	if config.Dir == "" {
		return nil, errors.New("config.dir is required")
	}
	dir, err := filepath.Abs(config.Dir)
	if err != nil {
		return nil, err
	}
	if err := os.MkdirAll(dir, 0700); err != nil {
		return nil, err
	}
	config.Dir = dir
	config.Env = cloneEnv(config.Env)
	if err := validateEnv(config.Env); err != nil {
		return nil, err
	}
	s := &sessionServer{
		config: config, hook: hook, mux: http.NewServeMux(),
		sessions: make(map[string]*serverSession),
		sockets:  make(map[*websocket.Conn]string),
	}
	s.catalog = newModelCatalog(&s.config.Module)
	if err := s.loadSessions(); err != nil {
		return nil, err
	}
	assets, err := fs.Sub(gui.GUI, "gui")
	if err != nil {
		return nil, err
	}
	web := http.FileServer(http.FS(assets))
	workspacePage, err := fs.ReadFile(assets, "workspace.html")
	if err != nil {
		return nil, err
	}
	viewer, err := logviewer.NewHandler(config.Dir)
	if err != nil {
		return nil, fmt.Errorf("initialize log viewer: %w", err)
	}
	s.mux.Handle("GET /dev/", http.StripPrefix("/dev", viewer))
	s.mux.HandleFunc("GET /{$}", func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Query().Get("session") != "" {
			http.Redirect(w, r, "/workspace?"+r.URL.RawQuery, http.StatusTemporaryRedirect)
			return
		}
		w.Header().Set("Cache-Control", "no-cache")
		web.ServeHTTP(w, r)
	})
	s.mux.HandleFunc("GET /workspace", func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Query().Get("session") == "" {
			http.Redirect(w, r, "/", http.StatusTemporaryRedirect)
			return
		}
		w.Header().Set("Cache-Control", "no-cache")
		http.ServeContent(w, r, "workspace.html", time.Time{}, strings.NewReader(string(workspacePage)))
	})
	s.mux.Handle("GET /assets/", http.StripPrefix("/assets/", http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Cache-Control", "no-cache")
		web.ServeHTTP(w, r)
	})))
	s.mux.HandleFunc("GET /api/setup", s.getSetup)
	s.mux.HandleFunc("POST /api/setup", s.saveSetup)
	s.mux.HandleFunc("POST /api/setup/probe-models", s.probeSetupModels)
	s.mux.HandleFunc("POST /api/setup/test-mind", s.testSetupMind)
	s.mux.HandleFunc("POST /api/setup/test-todhorn", s.testSetupTodhorn)
	s.mux.HandleFunc("GET /api/models", s.listModels)
	s.mux.HandleFunc("POST /api/workspace/open", s.openWorkspace)
	s.mux.HandleFunc("POST /api/sessions", s.create)
	s.mux.HandleFunc("GET /api/sessions", s.list)
	s.mux.HandleFunc("GET /api/qa/metrics", s.qaMetrics)
	s.mux.HandleFunc("GET /api/sessions/{id}/qa", s.withReadSession(s.qaState))
	s.mux.HandleFunc("GET /api/sessions/{id}/qa/candidates/{candidate}/preview", s.withReadSession(s.qaPreview))
	s.mux.HandleFunc("POST /api/sessions/{id}/qa/review", s.withSession(true, s.qaReview))
	s.mux.HandleFunc("POST /api/sessions/{id}/qa/publish", s.withSession(true, s.qaPublish))
	s.mux.HandleFunc("DELETE /api/sessions/{id}", s.withSession(false, s.deleteSession))
	s.mux.HandleFunc("POST /api/sessions/{id}/resume", s.withSession(false, s.resume))
	s.mux.HandleFunc("POST /api/sessions/{id}/close", s.withSession(false, s.closeSession))
	s.mux.HandleFunc("POST /api/sessions/{id}/stop", s.stopExecution)
	s.mux.HandleFunc("GET /api/sessions/{id}/messages", s.withReadSession(s.messages))
	s.mux.HandleFunc("GET /api/sessions/{id}/env", s.withReadSession(s.getEnv))
	s.mux.HandleFunc("PATCH /api/sessions/{id}/env", s.withSession(true, s.setEnv))
	s.mux.HandleFunc("GET /api/sessions/{id}/files", s.withReadSession(s.files))
	s.mux.HandleFunc("GET /api/sessions/{id}/files/count", s.withReadSession(s.fileCount))
	s.mux.HandleFunc("PUT /api/sessions/{id}/files", s.withSession(true, s.upload))
	s.mux.HandleFunc("PATCH /api/sessions/{id}/files", s.withSession(true, s.renameFile))
	s.mux.HandleFunc("DELETE /api/sessions/{id}/files", s.withSession(true, s.deleteFile))
	s.mux.HandleFunc("GET /api/sessions/{id}/file", s.withReadSession(s.readFile))
	s.mux.HandleFunc("GET /api/sessions/{id}/preview/{path...}", s.withReadSession(s.previewFile))
	s.mux.HandleFunc("GET /api/sessions/{id}/path", s.withReadSession(s.filePath))
	s.mux.HandleFunc("GET /api/sessions/{id}/ws", s.websocket)
	s.mux.HandleFunc("GET /api/sessions/{id}/events", s.fileEvents)
	return s, nil
}

func (s *sessionServer) ServeHTTP(w http.ResponseWriter, r *http.Request) {
	defer func() {
		if value := recover(); value != nil {
			log.Printf("session API panic: %v", value)
			apiError(w, http.StatusInternalServerError, "session operation failed")
		}
	}()
	s.mux.ServeHTTP(w, r)
}

func apiJSON(w http.ResponseWriter, status int, value any) {
	w.Header().Set("Content-Type", "application/json")
	w.WriteHeader(status)
	if err := json.NewEncoder(w).Encode(value); err != nil {
		log.Printf("write session API response: %v", err)
	}
}

func apiError(w http.ResponseWriter, status int, message string) {
	apiJSON(w, status, map[string]string{"error": message})
}

func decodeBody(w http.ResponseWriter, r *http.Request, value any) bool {
	r.Body = http.MaxBytesReader(w, r.Body, maxJSONBody)
	decoder := json.NewDecoder(r.Body)
	decoder.DisallowUnknownFields()
	if err := decoder.Decode(value); err != nil {
		apiError(w, http.StatusBadRequest, "invalid JSON: "+err.Error())
		return false
	}
	if err := decoder.Decode(new(any)); err != io.EOF {
		apiError(w, http.StatusBadRequest, "expected exactly one JSON value")
		return false
	}
	return true
}

func cloneEnv(env map[string]string) map[string]string {
	result := make(map[string]string, len(env))
	for key, value := range env {
		result[key] = value
	}
	return result
}

func validateEnv(env map[string]string) error {
	for key, value := range env {
		if key == "" || strings.ContainsAny(key, "${}=\x00") || key == "SESSION_DIR" || key == "SESSION_USER_DIR" {
			return fmt.Errorf("invalid or reserved environment key %q", key)
		}
		// Workspace.Decode replaces every occurrence of each value.
		if value == "" || strings.ContainsRune(value, 0) {
			return fmt.Errorf("environment value for %q must be nonempty and contain no NUL", key)
		}
	}
	return nil
}

func (s *sessionServer) create(w http.ResponseWriter, r *http.Request) {
	var request struct {
		Name    string            `json:"name"`
		Project string            `json:"project,omitempty"`
		Env     map[string]string `json:"env"`
	}
	if !decodeBody(w, r, &request) {
		return
	}
	if strings.TrimSpace(request.Name) == "" {
		apiError(w, http.StatusBadRequest, "name is required")
		return
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.closing {
		apiError(w, http.StatusServiceUnavailable, "server is closing")
		return
	}
	env := cloneEnv(s.config.Env)
	for key, value := range s.projectSessionEnv(request.Project) {
		env[key] = value
	}
	for key, value := range request.Env {
		env[key] = value
	}
	if err := validateEnv(env); err != nil {
		apiError(w, http.StatusBadRequest, err.Error())
		return
	}
	entry, err := s.newEntry(request.Name, env)
	if err != nil {
		fileError(w, err)
		return
	}
	apiJSON(w, http.StatusCreated, entry.info())
}

func (s *sessionServer) list(w http.ResponseWriter, r *http.Request) {
	s.mu.RLock()
	defer s.mu.RUnlock()
	result := make([]sessionInfo, 0, len(s.sessions))
	for _, entry := range s.sessions {
		result = append(result, entry.info())
	}
	sort.Slice(result, func(i, j int) bool { return result[i].CreatedAt.Before(result[j].CreatedAt) })
	apiJSON(w, http.StatusOK, result)
}

func (s *sessionServer) acquire(id string) (*serverSession, int, string) {
	s.mu.RLock()
	defer s.mu.RUnlock()
	if s.closing {
		return nil, http.StatusServiceUnavailable, "server is closing"
	}
	entry := s.sessions[id]
	if entry == nil {
		return nil, http.StatusNotFound, "session not found"
	}
	if !entry.gate.TryLock() {
		return nil, http.StatusConflict, "session is busy"
	}
	return entry, 0, ""
}

type sessionHandler func(http.ResponseWriter, *http.Request, *serverSession)

func (s *sessionServer) withSession(active bool, handler sessionHandler) http.HandlerFunc {
	return func(w http.ResponseWriter, r *http.Request) {
		entry, status, message := s.acquire(r.PathValue("id"))
		if entry == nil {
			apiError(w, status, message)
			return
		}
		defer entry.gate.Unlock()
		entry.lifetime.Lock()
		defer entry.lifetime.Unlock()
		if active && entry.session == nil {
			apiError(w, http.StatusConflict, "session is closed; resume it first")
			return
		}
		handler(w, r, entry)
	}
}

func (s *sessionServer) withReadSession(handler sessionHandler) http.HandlerFunc {
	return func(w http.ResponseWriter, r *http.Request) {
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
		entry.lifetime.RLock()
		defer entry.lifetime.RUnlock()
		if entry.state.Load() == "deleted" {
			apiError(w, http.StatusNotFound, "session not found")
			return
		}
		if entry.session == nil {
			apiError(w, http.StatusConflict, "session is closed; resume it first")
			return
		}
		handler(w, r, entry)
	}
}

func (s *sessionServer) resume(w http.ResponseWriter, r *http.Request, entry *serverSession) {
	if entry.session != nil {
		apiError(w, http.StatusConflict, "session is already active")
		return
	}
	entry.session = core.ResumeSession(entry.dir, s.currentConfig(), s.hook, entry.env)
	entry.state.Store("active")
	apiJSON(w, http.StatusOK, entry.info())
}

func (s *sessionServer) closeSession(w http.ResponseWriter, r *http.Request, entry *serverSession) {
	if entry.session != nil {
		entry.session.Close()
		entry.session = nil
		entry.state.Store("closed")
	}
	apiJSON(w, http.StatusOK, entry.info())
}

func (s *sessionServer) stopExecution(w http.ResponseWriter, r *http.Request) {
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
	entry.execution.Lock()
	cancel := entry.cancel
	entry.execution.Unlock()
	if cancel == nil {
		apiError(w, http.StatusConflict, "session is not running")
		return
	}
	cancel()
	apiJSON(w, http.StatusAccepted, map[string]string{"status": "stopping"})
}

func (s *sessionServer) messages(w http.ResponseWriter, r *http.Request, entry *serverSession) {
	history := entry.session.HistoryMessage()
	if history == nil {
		history = []core.MessageEntry{}
	}
	data, err := json.Marshal(history)
	if err != nil {
		log.Printf("encode session history: %v", err)
		apiError(w, http.StatusInternalServerError, "encode session history failed")
		return
	}
	data = append(data, '\n')
	etag := fmt.Sprintf(`"%x"`, sha256.Sum256(data))
	w.Header().Set("ETag", etag)
	w.Header().Set("Cache-Control", "private, no-cache")
	for _, value := range strings.Split(r.Header.Get("If-None-Match"), ",") {
		if value = strings.TrimSpace(value); value == "*" || strings.TrimPrefix(value, "W/") == etag {
			w.WriteHeader(http.StatusNotModified)
			return
		}
	}
	w.Header().Set("Content-Type", "application/json")
	if _, err := w.Write(data); err != nil {
		log.Printf("write session history: %v", err)
	}
}

func (s *sessionServer) getEnv(w http.ResponseWriter, r *http.Request, entry *serverSession) {
	apiJSON(w, http.StatusOK, entry.env)
}

func (s *sessionServer) setEnv(w http.ResponseWriter, r *http.Request, entry *serverSession) {
	var env map[string]string
	if !decodeBody(w, r, &env) {
		return
	}
	if env == nil {
		apiError(w, http.StatusBadRequest, "expected an environment object")
		return
	}
	if err := validateEnv(env); err != nil {
		apiError(w, http.StatusBadRequest, err.Error())
		return
	}
	updated := cloneEnv(entry.env)
	for key, value := range env {
		updated[key] = value
	}
	if err := entry.save(updated); err != nil {
		fileError(w, err)
		return
	}
	for key, value := range env {
		entry.session.Workspace().SetEnv(key, value)
	}
	entry.env = updated
	apiJSON(w, http.StatusOK, entry.env)
}

func fileError(w http.ResponseWriter, err error) {
	status := http.StatusInternalServerError
	if errors.Is(err, os.ErrNotExist) {
		status = http.StatusNotFound
	} else if errors.Is(err, os.ErrPermission) {
		status = http.StatusForbidden
	}
	log.Printf("session file operation: %v", err)
	apiError(w, status, err.Error())
}

func userPath(w http.ResponseWriter, r *http.Request) (string, bool) {
	name := r.URL.Query().Get("path")
	if name == "" {
		name = "."
	}
	if !filepath.IsLocal(name) || strings.ContainsRune(name, 0) {
		apiError(w, http.StatusBadRequest, "path must be relative to the session user directory")
		return "", false
	}
	return filepath.Clean(name), true
}

func openUserRoot(w http.ResponseWriter, entry *serverSession) *os.Root {
	root, err := os.OpenRoot(entry.session.Workspace().SessionUserDir())
	if err != nil {
		fileError(w, err)
		return nil
	}
	return root
}

func (s *sessionServer) files(w http.ResponseWriter, r *http.Request, entry *serverSession) {
	name, ok := userPath(w, r)
	if !ok {
		return
	}
	root := openUserRoot(w, entry)
	if root == nil {
		return
	}
	defer root.Close()
	dir, err := root.Open(name)
	if err != nil {
		fileError(w, err)
		return
	}
	defer dir.Close()
	items, err := dir.ReadDir(-1)
	if err != nil {
		fileError(w, err)
		return
	}
	type fileInfo struct {
		Name  string `json:"name"`
		Path  string `json:"path"`
		IsDir bool   `json:"isDir"`
	}
	result := make([]fileInfo, 0, len(items))
	for _, item := range items {
		result = append(result, fileInfo{item.Name(), filepath.ToSlash(filepath.Join(name, item.Name())), item.IsDir()})
	}
	sort.Slice(result, func(i, j int) bool { return result[i].Name < result[j].Name })
	apiJSON(w, http.StatusOK, result)
}

func (s *sessionServer) fileCount(w http.ResponseWriter, r *http.Request, entry *serverSession) {
	root := openUserRoot(w, entry)
	if root == nil {
		return
	}
	defer root.Close()
	count := 0
	err := fs.WalkDir(root.FS(), ".", func(path string, item fs.DirEntry, err error) error {
		if err != nil {
			// A file may disappear while an external tool is modifying the workspace.
			if path != "." && errors.Is(err, os.ErrNotExist) {
				return nil
			}
			return err
		}
		if err := r.Context().Err(); err != nil {
			return err
		}
		if item.Type().IsRegular() {
			count++
		}
		return nil
	})
	if err != nil {
		fileError(w, err)
		return
	}
	apiJSON(w, http.StatusOK, map[string]int{"count": count})
}

func (s *sessionServer) upload(w http.ResponseWriter, r *http.Request, entry *serverSession) {
	name, ok := userPath(w, r)
	if !ok {
		return
	}
	if name == "." {
		apiError(w, http.StatusBadRequest, "cannot replace the user directory")
		return
	}
	root := openUserRoot(w, entry)
	if root == nil {
		return
	}
	defer root.Close()
	exclusive := r.Header.Get("If-None-Match") == "*"
	if r.URL.Query().Get("directory") == "true" {
		var err error
		if exclusive {
			err = root.MkdirAll(filepath.Dir(name), 0755)
			if err == nil {
				err = root.Mkdir(name, 0755)
			}
			if errors.Is(err, os.ErrExist) {
				apiError(w, http.StatusPreconditionFailed, "path already exists")
				return
			}
		} else {
			err = root.MkdirAll(name, 0755)
		}
		if err != nil {
			fileError(w, err)
			return
		}
		w.WriteHeader(http.StatusNoContent)
		return
	}
	if exclusive {
		if _, err := root.Lstat(name); err == nil {
			apiError(w, http.StatusPreconditionFailed, "path already exists")
			return
		} else if !errors.Is(err, os.ErrNotExist) {
			fileError(w, err)
			return
		}
	}
	if err := root.MkdirAll(filepath.Dir(name), 0755); err != nil {
		fileError(w, err)
		return
	}
	// Stage uploads so an interrupted body never replaces an existing file.
	temp := filepath.Join(filepath.Dir(name), ".upload-"+uuid.NewString())
	file, err := root.OpenFile(temp, os.O_CREATE|os.O_EXCL|os.O_WRONLY, 0600)
	if err != nil {
		fileError(w, err)
		return
	}
	defer func() {
		if err := root.Remove(temp); err != nil && !errors.Is(err, os.ErrNotExist) {
			log.Printf("remove staged upload: %v", err)
		}
	}()
	_, copyErr := io.Copy(file, r.Body)
	closeErr := file.Close()
	if err := errors.Join(copyErr, closeErr); err != nil {
		fileError(w, err)
		return
	}
	if exclusive {
		err = root.Link(temp, name)
	} else {
		err = root.Rename(temp, name)
	}
	if errors.Is(err, os.ErrExist) && exclusive {
		apiError(w, http.StatusPreconditionFailed, "path already exists")
		return
	}
	if err != nil {
		fileError(w, err)
		return
	}
	w.WriteHeader(http.StatusNoContent)
}

func (s *sessionServer) readFile(w http.ResponseWriter, r *http.Request, entry *serverSession) {
	name, ok := userPath(w, r)
	if !ok {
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
		apiError(w, http.StatusBadRequest, "path must name a regular file")
		return
	}
	w.Header().Set("X-Content-Type-Options", "nosniff")
	w.Header().Set("Content-Disposition", "attachment")
	w.Header().Set("Cache-Control", "no-store")
	http.ServeContent(w, r, info.Name(), info.ModTime(), file)
}

func (s *sessionServer) renameFile(w http.ResponseWriter, r *http.Request, entry *serverSession) {
	name, ok := userPath(w, r)
	if !ok {
		return
	}
	var request struct {
		Name string `json:"name"`
	}
	if !decodeBody(w, r, &request) {
		return
	}
	if name == "." || strings.TrimSpace(request.Name) == "" || request.Name == "." || request.Name == ".." ||
		strings.ContainsAny(request.Name, "/\\\x00") {
		apiError(w, http.StatusBadRequest, "name must be a nonempty filename in the same directory")
		return
	}
	root := openUserRoot(w, entry)
	if root == nil {
		return
	}
	defer root.Close()
	parent, err := root.OpenRoot(filepath.Dir(name))
	if err != nil {
		fileError(w, err)
		return
	}
	defer parent.Close()
	oldName := filepath.Base(name)
	if _, err := parent.Lstat(oldName); err != nil {
		fileError(w, err)
		return
	}
	if oldName == request.Name {
		w.WriteHeader(http.StatusNoContent)
		return
	}
	directory, err := parent.Open(".")
	if err != nil {
		fileError(w, err)
		return
	}
	defer directory.Close()
	if err := renameFileEntry(directory, oldName, request.Name); err != nil {
		if errors.Is(err, os.ErrExist) {
			apiError(w, http.StatusConflict, "a file or directory with that name already exists")
		} else {
			fileError(w, err)
		}
		return
	}
	w.WriteHeader(http.StatusNoContent)
}

func (s *sessionServer) deleteFile(w http.ResponseWriter, r *http.Request, entry *serverSession) {
	name, ok := userPath(w, r)
	if !ok {
		return
	}
	if name == "." {
		apiError(w, http.StatusBadRequest, "cannot delete the user directory")
		return
	}
	root := openUserRoot(w, entry)
	if root == nil {
		return
	}
	defer root.Close()
	if _, err := root.Lstat(name); err != nil {
		fileError(w, err)
		return
	}
	if err := root.RemoveAll(name); err != nil {
		fileError(w, err)
		return
	}
	w.WriteHeader(http.StatusNoContent)
}

func (s *sessionServer) filePath(w http.ResponseWriter, r *http.Request, entry *serverSession) {
	name, ok := userPath(w, r)
	if !ok {
		return
	}
	root := openUserRoot(w, entry)
	if root == nil {
		return
	}
	defer root.Close()
	if _, err := root.Stat(name); err != nil {
		fileError(w, err)
		return
	}
	apiJSON(w, http.StatusOK, map[string]string{"path": filepath.Join(root.Name(), name)})
}

type postRequest struct {
	ID          string   `json:"id"`
	Input       string   `json:"input"`
	Model       string   `json:"model"`
	CurrentFile string   `json:"currentFile,omitempty"`
	Attachments []string `json:"attachments,omitempty"`
	Environment []string `json:"environment,omitempty"`
}

type socketEvent struct {
	Type      string              `json:"type"`
	ID        string              `json:"id,omitempty"`
	Status    int                 `json:"status,omitempty"`
	Error     string              `json:"error,omitempty"`
	Chunk     *core.ModelChunk    `json:"chunk,omitempty"`
	Response  *core.ModelResponse `json:"response,omitempty"`
	Path      string              `json:"path,omitempty"`
	Operation string              `json:"operation,omitempty"`
}

func sendEvent(conn *websocket.Conn, event socketEvent) error {
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	return wsjson.Write(ctx, conn, event)
}

func (s *sessionServer) acceptSocket(w http.ResponseWriter, r *http.Request) *websocket.Conn {
	s.mu.Lock()
	if s.closing {
		s.mu.Unlock()
		apiError(w, http.StatusServiceUnavailable, "server is closing")
		return nil
	}
	if s.sessions[r.PathValue("id")] == nil {
		s.mu.Unlock()
		apiError(w, http.StatusNotFound, "session not found")
		return nil
	}
	conn, err := websocket.Accept(w, r, nil)
	if err != nil {
		s.mu.Unlock()
		log.Printf("accept session WebSocket: %v", err)
		return nil
	}
	s.sockets[conn] = r.PathValue("id")
	s.mu.Unlock()
	return conn
}

func (s *sessionServer) releaseSocket(conn *websocket.Conn) {
	conn.CloseNow()
	s.mu.Lock()
	delete(s.sockets, conn)
	s.mu.Unlock()
}

func (s *sessionServer) websocket(w http.ResponseWriter, r *http.Request) {
	conn := s.acceptSocket(w, r)
	if conn == nil {
		return
	}
	defer s.releaseSocket(conn)
	conn.SetReadLimit(maxJSONBody)
	for {
		kind, data, err := conn.Read(r.Context())
		if err != nil {
			return
		}
		var request postRequest
		if kind != websocket.MessageText || json.Unmarshal(data, &request) != nil ||
			(strings.TrimSpace(request.Input) == "" && len(request.Attachments) == 0) {
			if sendEvent(conn, socketEvent{Type: "error", Status: 400, Error: "expected JSON with nonempty input or attachments"}) != nil {
				return
			}
			continue
		}
		if request.Model == "" {
			if models := s.catalog.List(r.Context()); len(models) > 0 {
				request.Model = models[0]
			}
		}
		if !s.allowedModel(request.Model) {
			if sendEvent(conn, socketEvent{Type: "error", ID: request.ID, Status: 400, Error: "model is not configured"}) != nil {
				return
			}
			continue
		}
		entry, status, message := s.acquire(r.PathValue("id"))
		if entry == nil {
			if sendEvent(conn, socketEvent{Type: "error", ID: request.ID, Status: status, Error: message}) != nil {
				return
			}
			continue
		}
		entry.lifetime.RLock()
		if entry.session == nil {
			entry.lifetime.RUnlock()
			entry.gate.Unlock()
			if sendEvent(conn, socketEvent{Type: "error", ID: request.ID, Status: 409, Error: "session is closed; resume it first"}) != nil {
				return
			}
			continue
		}
		if err := preparePost(entry, &request); err != nil {
			entry.lifetime.RUnlock()
			entry.gate.Unlock()
			if sendEvent(conn, socketEvent{Type: "error", ID: request.ID, Status: 400, Error: err.Error()}) != nil {
				return
			}
			continue
		}
		ctx, cancel := context.WithCancel(context.Background())
		entry.execution.Lock()
		entry.cancel = cancel
		entry.executionID = request.ID
		entry.execution.Unlock()
		entry.state.Store("running")
		go s.post(ctx, cancel, conn, entry, request)
	}
}

// allowedModel 以网关实时清单为准，网关不可用时回落到 config.module.models。
func (s *sessionServer) allowedModel(model string) bool {
	return s.catalog.Allows(model)
}

// listModels 供界面打开模型菜单时刷新清单。
func (s *sessionServer) listModels(w http.ResponseWriter, r *http.Request) {
	// 界面每次打开模型菜单都会打到这里：清单过期就同步一次网关，
	// 这样 magpie 里新增/删除的供应商无需改配置、无需重启即可看到。
	ctx, cancel := context.WithTimeout(r.Context(), 3*time.Second)
	s.catalog.RefreshIfStale(ctx)
	cancel()
	models := s.catalog.List(r.Context())
	updated, err := s.catalog.Status()
	payload := struct {
		Models    []string `json:"models"`
		UpdatedAt string   `json:"updatedAt,omitempty"`
		Error     string   `json:"error,omitempty"`
	}{Models: models}
	if !updated.IsZero() {
		payload.UpdatedAt = updated.UTC().Format(time.RFC3339)
	}
	if err != nil {
		payload.Error = err.Error()
	}
	apiJSON(w, http.StatusOK, payload)
}

func (s *sessionServer) post(ctx context.Context, cancel context.CancelFunc, conn *websocket.Conn, entry *serverSession, request postRequest) {
	defer cancel()
	defer func() {
		entry.execution.Lock()
		if entry.executionID == request.ID {
			entry.cancel = nil
			entry.executionID = ""
		}
		entry.execution.Unlock()
	}()
	disconnected := false
	send := func(event socketEvent) {
		if disconnected {
			return
		}
		if err := sendEvent(conn, event); err != nil {
			disconnected = true
			log.Printf("stream session %s: %v", entry.id, err)
		}
	}
	send(socketEvent{Type: "started", ID: request.ID})
	response, err := executePost(ctx, entry, request, func(chunk core.ModelChunk) {
		send(socketEvent{Type: "chunk", ID: request.ID, Chunk: &chunk})
	})
	entry.state.Store("active")
	entry.lifetime.RUnlock()
	entry.gate.Unlock()
	if err != nil {
		log.Printf("post to session %s: %v", entry.id, err)
		if errors.Is(err, context.Canceled) {
			send(socketEvent{Type: "stopped", ID: request.ID})
			return
		}
		send(socketEvent{Type: "error", ID: request.ID, Status: 500, Error: err.Error()})
		return
	}
	send(socketEvent{Type: "done", ID: request.ID, Response: response})
}

func executePost(ctx context.Context, entry *serverSession, request postRequest, streaming core.Streaming) (response *core.ModelResponse, err error) {
	defer func() {
		if value := recover(); value != nil {
			log.Printf("post to session %s panic: %v", entry.id, value)
			err = errors.New("session execution failed")
		}
	}()
	return entry.session.PostContext(ctx, request.Input, request.Model, streaming)
}

func (s *sessionServer) Close() {
	s.mu.Lock()
	s.closing = true
	entries := make([]*serverSession, 0, len(s.sessions))
	for _, entry := range s.sessions {
		entries = append(entries, entry)
	}
	for conn := range s.sockets {
		conn.CloseNow()
	}
	s.mu.Unlock()
	for _, entry := range entries {
		entry.execution.Lock()
		if entry.cancel != nil {
			entry.cancel()
		}
		entry.execution.Unlock()
		entry.gate.Lock()
		entry.lifetime.Lock()
		if entry.session != nil {
			entry.session.Close()
			entry.session = nil
			entry.state.Store("closed")
		}
		entry.lifetime.Unlock()
		entry.gate.Unlock()
	}
}
