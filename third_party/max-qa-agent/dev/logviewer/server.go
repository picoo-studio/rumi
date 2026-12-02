package logviewer

import (
	"embed"
	"encoding/json"
	"errors"
	"fmt"
	"io/fs"
	"log"
	"net/http"
	"strconv"
)

//go:embed web/*
var assets embed.FS

func NewHandler(root string) (http.Handler, error) {
	store, err := NewStore(root)
	if err != nil {
		return nil, err
	}
	web, err := fs.Sub(assets, "web")
	if err != nil {
		return nil, fmt.Errorf("load viewer assets: %w", err)
	}
	mux := http.NewServeMux()
	mux.HandleFunc("GET /api/sessions", func(w http.ResponseWriter, r *http.Request) {
		sessions, err := store.Sessions(r.Context())
		if err != nil {
			writeAPIError(w, err)
			return
		}
		writeJSON(w, http.StatusOK, struct {
			Root     string    `json:"root"`
			Sessions []Session `json:"sessions"`
		}{Root: store.root, Sessions: sessions})
	})
	mux.HandleFunc("GET /api/sessions/{session}/rounds", func(w http.ResponseWriter, r *http.Request) {
		overview, err := store.Overview(r.Context(), r.PathValue("session"))
		if err != nil {
			writeAPIError(w, err)
			return
		}
		writeJSON(w, http.StatusOK, overview)
	})
	mux.HandleFunc("GET /api/sessions/{session}/rounds/search", func(w http.ResponseWriter, r *http.Request) {
		ids, err := store.SearchRounds(r.Context(), r.PathValue("session"), r.URL.Query().Get("q"))
		if err != nil {
			writeAPIError(w, err)
			return
		}
		writeJSON(w, http.StatusOK, struct {
			IDs []int64 `json:"ids"`
		}{IDs: ids})
	})
	mux.HandleFunc("GET /api/sessions/{session}/rounds/{round}", func(w http.ResponseWriter, r *http.Request) {
		id, err := strconv.ParseInt(r.PathValue("round"), 10, 64)
		if err != nil || id < 1 {
			writeJSON(w, http.StatusBadRequest, map[string]string{"error": "round must be a positive integer"})
			return
		}
		detail, err := store.Round(r.Context(), r.PathValue("session"), id)
		if err != nil {
			writeAPIError(w, err)
			return
		}
		writeJSON(w, http.StatusOK, detail)
	})
	mux.HandleFunc("GET /api/sessions/{session}/history", func(w http.ResponseWriter, r *http.Request) {
		query := HistoryQuery{Limit: 100, State: "all", Role: r.URL.Query().Get("role"), Search: r.URL.Query().Get("q")}
		if value := r.URL.Query().Get("offset"); value != "" {
			offset, err := strconv.Atoi(value)
			if err != nil {
				writeAPIError(w, fmt.Errorf("%w: offset must be an integer", ErrInvalidQuery))
				return
			}
			query.Offset = offset
		}
		if value := r.URL.Query().Get("limit"); value != "" {
			limit, err := strconv.Atoi(value)
			if err != nil {
				writeAPIError(w, fmt.Errorf("%w: limit must be an integer", ErrInvalidQuery))
				return
			}
			query.Limit = limit
		}
		if value := r.URL.Query().Get("state"); value != "" {
			query.State = value
		}
		page, err := store.History(r.Context(), r.PathValue("session"), query)
		if err != nil {
			writeAPIError(w, err)
			return
		}
		writeJSON(w, http.StatusOK, page)
	})
	mux.HandleFunc("GET /api/", func(w http.ResponseWriter, r *http.Request) {
		writeJSON(w, http.StatusNotFound, map[string]string{"error": "API route not found"})
	})
	mux.Handle("GET /", http.FileServer(http.FS(web)))
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Cache-Control", "no-store")
		w.Header().Set("X-Content-Type-Options", "nosniff")
		w.Header().Set("Referrer-Policy", "no-referrer")
		w.Header().Set("Content-Security-Policy", "default-src 'self'; script-src 'self'; style-src 'self'; img-src 'self' data:; connect-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'")
		mux.ServeHTTP(w, r)
	}), nil
}

func writeAPIError(w http.ResponseWriter, err error) {
	status := http.StatusInternalServerError
	if errors.Is(err, ErrNotFound) {
		status = http.StatusNotFound
	} else if errors.Is(err, ErrInvalidQuery) {
		status = http.StatusBadRequest
	} else {
		log.Printf("log viewer: %v", err)
	}
	writeJSON(w, status, map[string]string{"error": err.Error()})
}

func writeJSON(w http.ResponseWriter, status int, value any) {
	data, err := json.Marshal(value)
	if err != nil {
		log.Printf("encode log viewer response: %v", err)
		http.Error(w, "could not encode response", http.StatusInternalServerError)
		return
	}
	w.Header().Set("Content-Type", "application/json; charset=utf-8")
	w.WriteHeader(status)
	if _, err := w.Write(data); err != nil {
		log.Printf("write log viewer response: %v", err)
	}
}
