package main

import (
	"agent/core"
	"crypto/sha256"
	"fmt"
	"net/http"
	"strings"
)

func (s *sessionServer) qaState(w http.ResponseWriter, r *http.Request, entry *serverSession) {
	w.Header().Set("Cache-Control", "no-store")
	state, err := entry.session.QA().Snapshot(r.URL.Query().Get("plan"))
	if err != nil {
		apiError(w, http.StatusInternalServerError, "read execution ledger: "+err.Error())
		return
	}
	apiJSON(w, http.StatusOK, state)
}

func (s *sessionServer) qaPreview(w http.ResponseWriter, r *http.Request, entry *serverSession) {
	w.Header().Set("Cache-Control", "no-store")
	content, err := entry.session.QA().CandidatePreview(r.PathValue("candidate"))
	if err != nil {
		apiError(w, http.StatusBadRequest, err.Error())
		return
	}
	apiJSON(w, http.StatusOK, map[string]string{"content": content, "sha256": fmt.Sprintf("%x", sha256.Sum256([]byte(content)))})
}

func (s *sessionServer) qaReview(w http.ResponseWriter, r *http.Request, entry *serverSession) {
	var request struct {
		CandidateID string `json:"candidate_id"`
		Decision    string `json:"decision"`
		Note        string `json:"note"`
		Confirmed   bool   `json:"confirmed"`
	}
	if !decodeBody(w, r, &request) {
		return
	}
	if !request.Confirmed {
		apiError(w, http.StatusBadRequest, "explicit human review confirmation is required")
		return
	}
	cfg := s.currentConfig()
	request.Note = entry.session.Workspace().Decode(request.Note)
	if len(cfg.Module.ApiKey) >= 4 {
		request.Note = strings.ReplaceAll(request.Note, cfg.Module.ApiKey, "[REDACTED]")
	}
	if err := entry.session.QA().ReviewCandidate(request.CandidateID, request.Decision, request.Note); err != nil {
		apiError(w, http.StatusConflict, err.Error())
		return
	}
	apiJSON(w, http.StatusOK, map[string]bool{"saved": true})
}

func (s *sessionServer) qaPublish(w http.ResponseWriter, r *http.Request, entry *serverSession) {
	var request struct {
		CandidateID string `json:"candidate_id"`
		SHA256      string `json:"sha256"`
		Confirmed   bool   `json:"confirmed"`
	}
	if !decodeBody(w, r, &request) {
		return
	}
	if !request.Confirmed {
		apiError(w, http.StatusBadRequest, "confirm the publication preview explicitly")
		return
	}
	name, err := entry.session.QA().PublishCandidate(request.CandidateID, s.currentConfig().Knowledge, request.SHA256)
	if err != nil {
		apiError(w, http.StatusConflict, err.Error())
		return
	}
	apiJSON(w, http.StatusOK, map[string]string{"file": name})
}

func (s *sessionServer) qaMetrics(w http.ResponseWriter, r *http.Request) {
	w.Header().Set("Cache-Control", "no-store")
	s.mu.RLock()
	entries := make([]*serverSession, 0, len(s.sessions))
	for _, entry := range s.sessions {
		entries = append(entries, entry)
	}
	s.mu.RUnlock()
	total := core.QAMetrics{Cases: map[string]int{}, Candidates: map[string]int{}}
	sessions := 0
	for _, entry := range entries {
		entry.lifetime.RLock()
		if entry.state.Load() == "deleted" {
			entry.lifetime.RUnlock()
			continue
		}
		metrics, err := core.ReadQAMetrics(entry.dir)
		entry.lifetime.RUnlock()
		if err != nil {
			apiError(w, http.StatusInternalServerError, "read QA metrics for session "+entry.id+": "+err.Error())
			return
		}
		sessions++
		for key, value := range metrics.Cases {
			total.Cases[key] += value
		}
		for key, value := range metrics.Candidates {
			total.Candidates[key] += value
		}
		total.Attempts += metrics.Attempts
		total.Interruptions += metrics.Interruptions
		total.ToolCalls += metrics.ToolCalls
		total.ToolErrors += metrics.ToolErrors
		total.RejectedToolCalls += metrics.RejectedToolCalls
		total.UncertainToolCalls += metrics.UncertainToolCalls
		total.ToolDurationMS += metrics.ToolDurationMS
		total.RetrievedSources += metrics.RetrievedSources
		total.Adoptions += metrics.Adoptions
		total.ReportedHelped += metrics.ReportedHelped
		total.ReportedNoEffect += metrics.ReportedNoEffect
		total.ReportedBlocked += metrics.ReportedBlocked
	}
	apiJSON(w, http.StatusOK, map[string]any{"sessions": sessions, "metrics": total,
		"scope": "local instance; retrieved is not adopted; reuse outcomes are reported observations, not causal proof or measured time savings"})
}
