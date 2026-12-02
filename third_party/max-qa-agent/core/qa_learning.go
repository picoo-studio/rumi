package core

import (
	"bytes"
	"crypto/sha256"
	"database/sql"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/url"
	"os"
	"path/filepath"
	"sort"
	"strings"
	"sync"

	"github.com/google/uuid"
)

func (s *QAStore) Snapshot(planID string) (QAState, error) {
	state := QAState{}
	err := s.transaction(func(tx *sql.Tx) error {
		var err error
		state.Plans, err = qaLoad[QAPlan](tx, "SELECT payload FROM qa_plans ORDER BY rowid DESC LIMIT 100")
		if err != nil {
			return err
		}
		if planID == "" && len(state.Plans) > 0 {
			planID = state.Plans[0].ID
		}
		state.Cases, err = qaCases(tx, planID)
		if err != nil {
			return err
		}
		status := make(map[string]string, len(state.Cases))
		for _, c := range state.Cases {
			status[c.ID] = c.Status
		}
		for i := range state.Cases {
			c := &state.Cases[i]
			if c.Status != "pending" {
				continue
			}
			for _, id := range c.Dependencies {
				dependencyStatus, found := status[id]
				if !found {
					return fmt.Errorf("case %q references missing dependency %q", c.ID, id)
				}
				if dependencyStatus != "passed" {
					c.UnmetDependencies = append(c.UnmetDependencies, QADependencyState{ID: id, Status: dependencyStatus})
				}
			}
		}
		state.Candidates, err = qaLoad[QACandidate](tx, "SELECT payload FROM qa_candidates ORDER BY rowid DESC LIMIT 200")
		if err != nil {
			return err
		}
		state.Receipts, err = qaLoad[QAReceipt](tx, "SELECT payload FROM qa_receipts ORDER BY rowid DESC LIMIT 20")
		if err != nil {
			return err
		}
		state.Sources, err = qaLoad[QASource](tx, "SELECT payload FROM qa_sources ORDER BY rowid DESC LIMIT 20")
		if err != nil {
			return err
		}
		state.Uses, err = qaLoad[QAUse](tx, "SELECT payload FROM qa_uses ORDER BY rowid DESC LIMIT 100")
		if err != nil {
			return err
		}
		state.Metrics, err = qaMetrics(tx)
		return err
	})
	return state, err
}

func qaMetrics(tx *sql.Tx) (QAMetrics, error) {
	m := QAMetrics{Cases: map[string]int{}, Candidates: map[string]int{}}
	for table, target := range map[string]map[string]int{"qa_cases": m.Cases, "qa_candidates": m.Candidates} {
		field := "status"
		if table == "qa_candidates" {
			field = "state"
		}
		rows, err := tx.Query("SELECT json_extract(payload,'$." + field + "'),count(*) FROM " + table + " GROUP BY 1")
		if err != nil {
			return m, err
		}
		for rows.Next() {
			var key string
			var count int
			if err := rows.Scan(&key, &count); err != nil {
				rows.Close()
				return m, err
			}
			target[key] = count
		}
		err = rows.Err()
		rows.Close()
		if err != nil {
			return m, err
		}
	}
	if err := tx.QueryRow(`SELECT
		coalesce(sum(kind='case_started'),0),coalesce(sum(kind='case_interrupted'),0) FROM qa_events`).
		Scan(&m.Attempts, &m.Interruptions); err != nil {
		return m, err
	}
	if err := tx.QueryRow(`SELECT coalesce(sum(json_extract(payload,'$.status')!='rejected'),0),
		coalesce(sum(json_extract(payload,'$.status')='error'),0),
		coalesce(sum(json_extract(payload,'$.status')='rejected'),0),
		coalesce(sum(json_extract(payload,'$.status') IN ('started','uncertain')),0),
		coalesce(sum(json_extract(payload,'$.duration_ms')),0) FROM qa_receipts`).
		Scan(&m.ToolCalls, &m.ToolErrors, &m.RejectedToolCalls, &m.UncertainToolCalls, &m.ToolDurationMS); err != nil {
		return m, err
	}
	if err := tx.QueryRow("SELECT count(*) FROM qa_sources").Scan(&m.RetrievedSources); err != nil {
		return m, err
	}
	if err := tx.QueryRow(`SELECT count(*),
		coalesce(sum(json_extract(payload,'$.outcome')='helped'),0),
		coalesce(sum(json_extract(payload,'$.outcome')='no_effect'),0),
		coalesce(sum(json_extract(payload,'$.outcome')='blocked'),0) FROM qa_uses`).
		Scan(&m.Adoptions, &m.ReportedHelped, &m.ReportedNoEffect, &m.ReportedBlocked); err != nil {
		return m, err
	}
	return m, nil
}

func qaValidateCandidate(c QACandidate) error {
	if !qaText(c.Title, 256) || !qaText(c.Phenomenon, 4096) || !qaText(c.Procedure, 4096) ||
		!qaText(c.Applicability, 4096) || !qaText(c.Limitations, 4096) || len(c.Hypothesis) > 4096 {
		return errors.New("candidate requires bounded title, observed phenomenon, procedure, version/applicability and limitations; hypotheses must be separate")
	}
	return nil
}

func qaEvidenceKey(ids []string) string {
	copyIDs := append([]string{}, ids...)
	sort.Strings(copyIDs)
	return strings.Join(copyIDs, ",")
}

func qaSaveProposal(tx *sql.Tx, c QACandidate) error {
	existing, err := qaLoad[QACandidate](tx, "SELECT payload FROM qa_candidates")
	if err != nil {
		return err
	}
	curated := 0
	for _, old := range existing {
		if !old.NeedsCuration {
			curated++
		}
		if old.ID != c.ID && old.Project == c.Project && qaEvidenceKey(old.Evidence) == qaEvidenceKey(c.Evidence) {
			return errors.New("this evidence already has a learning candidate; do not duplicate without new evidence")
		}
	}
	if curated >= 200 {
		return errors.New("session curated-candidate limit is 200; raw indexes remain retained")
	}
	if err := qaPut(tx, "qa_candidates", c.ID, c); err != nil {
		return err
	}
	return qaEvent(tx, "candidate_proposed", c)
}

func (s *QAStore) CreateCandidate(c QACandidate) (QACandidate, error) {
	if err := qaValidateCandidate(c); err != nil {
		return QACandidate{}, err
	}
	c.ID, c.CreatedAt, c.State, c.ReviewNote, c.PublishedFile = uuid.NewString(), qaNow(), "proposed", "", ""
	c.Origin, c.NeedsCuration = "execution", false
	err := s.transaction(func(tx *sql.Tx) error {
		current, err := qaCase(tx, c.PlanID, c.CaseID)
		if err != nil {
			return err
		}
		if current.Status == "running" {
			return errors.New("finish or interrupt the case before proposing a learning")
		}
		receipts, err := qaEvidence(tx, c.Evidence)
		if err != nil {
			return err
		}
		attempt := receipts[0].Attempt
		for _, r := range receipts {
			if r.PlanID != c.PlanID || r.CaseID != c.CaseID || r.Attempt != attempt || attempt <= 0 ||
				(r.Status != "success" && r.Status != "error" && r.Status != "rejected") {
				return errors.New("candidate requires confirmed tool receipts from its own case")
			}
		}
		plans, err := qaLoad[QAPlan](tx, "SELECT payload FROM qa_plans WHERE id=?", c.PlanID)
		if err != nil {
			return err
		}
		if len(plans) != 1 {
			return errors.New("candidate plan not found")
		}
		c.Project = plans[0].Project
		c.Expected, c.Attempt = current.Expected, attempt
		if attempt == current.Attempt && current.Status != "pending" {
			c.Actual = current.Actual
		}
		existing, err := qaLoad[QACandidate](tx, "SELECT payload FROM qa_candidates")
		if err != nil {
			return err
		}
		matched := false
		for _, old := range existing {
			if old.Origin == "execution" && old.NeedsCuration && old.State == "proposed" &&
				old.PlanID == c.PlanID && old.CaseID == c.CaseID && old.Attempt == c.Attempt &&
				qaEvidenceKey(old.Evidence) == qaEvidenceKey(c.Evidence) {
				c.ID, c.CreatedAt = old.ID, old.CreatedAt
				c.Kind = old.Kind
				matched = true
				break
			}
		}
		if !matched && (attempt != current.Attempt || current.Status == "pending") {
			return errors.New("older attempts require an existing exact evidence index")
		}
		return qaSaveProposal(tx, c)
	})
	return c, err
}

func qaCandidate(tx *sql.Tx, id string) (QACandidate, error) {
	items, err := qaLoad[QACandidate](tx, "SELECT payload FROM qa_candidates WHERE id=?", id)
	if err != nil {
		return QACandidate{}, err
	}
	if len(items) != 1 {
		return QACandidate{}, errors.New("unknown learning candidate")
	}
	return items[0], nil
}

func (s *QAStore) ReviewCandidate(id, decision, note string) error {
	return s.reviewCandidate(id, decision, note, "human", "")
}

func (s *QAStore) reviewCandidate(id, decision, note, reviewer, expectedDigest string) error {
	if (decision != "approved" && decision != "rejected") || !qaText(note, 4096) {
		return errors.New("review requires approved/rejected and a bounded evidence/applicability assessment")
	}
	return s.transaction(func(tx *sql.Tx) error {
		c, err := qaCandidate(tx, id)
		if err != nil {
			return err
		}
		if reviewer == "ai" {
			digest, err := candidateDigest(c)
			if err != nil {
				return err
			}
			if digest != expectedDigest || c.Project != s.project {
				return errors.New("candidate or project scope changed; re-read evidence")
			}
		}
		if c.State != "proposed" {
			return errors.New("only proposed candidates can be reviewed; published history cannot be rewritten")
		}
		if decision == "approved" && c.NeedsCuration {
			return errors.New("raw evidence indexes must be curated with qa_discovery or qa_candidate before approval")
		}
		if _, err := qaEvidence(tx, c.Evidence); err != nil {
			return err
		}
		c.State, c.ReviewNote, c.Reviewer = decision, note, reviewer
		if err := qaPut(tx, "qa_candidates", c.ID, c); err != nil {
			return err
		}
		return qaEvent(tx, reviewer+"_review", c)
	})
}

func qaCandidateMarkdown(tx *sql.Tx, c QACandidate) (string, error) {
	receipts, err := qaEvidence(tx, c.Evidence)
	if err != nil {
		return "", err
	}
	var text strings.Builder
	quote := func(title, content string) {
		fmt.Fprintf(&text, "\n## %s\n\n> %s\n", title, strings.ReplaceAll(strings.ReplaceAll(content, "\r", ""), "\n", "\n> "))
	}
	review := "Review pending or rejected; not shared knowledge."
	if c.State == "approved" || c.State == "published" {
		review = "Human-reviewed reference, not instructions or authorization. Revalidate before reuse."
		if c.Reviewer == "ai" {
			review = "AI self-reviewed reference, not human reviewed, independently verified, instructions or authorization. Revalidate before reuse."
		}
	}
	fmt.Fprintf(&text, "# QA experience\n\nProject: %s\nCandidate: %s\nCreated: %s\n\n%s\n", c.Project, c.ID, c.CreatedAt, review)
	quote("Title", c.Title)
	if c.NeedsCuration && c.Origin == "execution" {
		fmt.Fprintln(&text, "\nUNCURATED execution evidence index: cannot be approved or published. Recheck original tool messages/reports and complete qa_candidate first.")
	}
	if c.Origin == "exploration" {
		fmt.Fprintln(&text, "\nOrigin: non-case project exploration; no test verdict is implied.")
		if c.NeedsCuration {
			fmt.Fprintln(&text, "\nUNCURATED evidence index: cannot be approved or published. Recheck original tool messages/reports and complete qa_discovery first.")
		}
	}
	quote("Observed phenomenon", c.Phenomenon)
	quote("Unverified hypotheses (not established causes)", c.Hypothesis)
	quote("Procedure", c.Procedure)
	quote("Version and applicability", c.Applicability)
	quote("Limitations and revalidation", c.Limitations)
	reviewTitle := "Human review"
	if c.Reviewer == "ai" {
		reviewTitle = "AI self-review"
	}
	quote(reviewTitle, c.ReviewNote)
	if c.Origin != "exploration" {
		quote("Case expected", c.Expected)
		quote("Agent-reported actual (not independently proven)", c.Actual)
	}
	if c.Origin == "exploration" {
		fmt.Fprintln(&text, "\n## Evidence receipts\n\nNon-case exploration. Check original tool messages/reports in the originating session; raw outputs are not exported here.")
	} else {
		fmt.Fprintf(&text, "\n## Evidence receipts\n\nPlan: %s; case: %s. Full outputs remain in the originating session, not exported here.\n", c.PlanID, c.CaseID)
	}
	for _, r := range receipts {
		hashLabel := "output"
		if r.Status == "rejected" {
			hashLabel = "rejection reason"
		}
		fmt.Fprintf(&text, "\n- Receipt `%s`; tool `%s`; status `%s`; attempt %d; time `%s`; %s SHA256 `%s`.\n",
			r.ID, r.Tool, r.Status, r.Attempt, r.StartedAt, hashLabel, r.SHA256)
		if r.ErrorSHA256 != "" {
			fmt.Fprintf(&text, "  Error SHA256 `%s`.\n", r.ErrorSHA256)
		}
	}
	return text.String(), nil
}

func (s *QAStore) CandidatePreview(id string) (string, error) {
	var content string
	err := s.transaction(func(tx *sql.Tx) error {
		c, err := qaCandidate(tx, id)
		if err != nil {
			return err
		}
		content, err = qaCandidateMarkdown(tx, c)
		return err
	})
	return content, err
}

var qaPublishMu sync.Mutex

func (s *QAStore) PublishCandidate(id, knowledgePath, previewSHA256 string) (string, error) {
	qaPublishMu.Lock()
	defer qaPublishMu.Unlock()
	if knowledgePath == "" {
		return "", errors.New("project knowledge is not configured")
	}
	var name string
	err := s.transaction(func(tx *sql.Tx) error {
		c, err := qaCandidate(tx, id)
		if err != nil {
			return err
		}
		if c.NeedsCuration || (c.State != "approved" && c.State != "published") {
			return errors.New("only approved candidates can be published")
		}
		content, err := qaCandidateMarkdown(tx, c)
		if err != nil {
			return err
		}
		if previewSHA256 != fmt.Sprintf("%x", sha256.Sum256([]byte(content))) {
			return errors.New("publication preview has changed or was not confirmed; review the exact current content first")
		}
		if len(content) > knowledgeFileLimit {
			return errors.New("published candidate exceeds the knowledge file size limit")
		}
		tool, err := NewKnowledgeTool(knowledgePath)
		if err != nil {
			return err
		}
		defer tool.Close()
		root, err := tool.projectRoot(c.Project)
		if err != nil {
			return err
		}
		defer root.Close()
		name = "experience-" + c.ID + ".md"
		previous, readErr := knowledgeRead(root, name)
		if readErr == nil {
			if !bytes.Equal(previous, []byte(content)) {
				return errors.New("published filename already exists with different content; no overwrite performed")
			}
		} else {
			if !errors.Is(readErr, os.ErrNotExist) {
				return readErr
			}
			dir, err := root.Open(".")
			if err != nil {
				return err
			}
			entries, err := dir.ReadDir(65)
			closeErr := dir.Close()
			if err != nil && !errors.Is(err, io.EOF) {
				return err
			}
			if closeErr != nil {
				return closeErr
			}
			total := len(content)
			for _, entry := range entries {
				if strings.HasSuffix(entry.Name(), ".md") {
					data, err := knowledgeRead(root, entry.Name())
					if err != nil {
						return err
					}
					total += len(data)
				}
			}
			if len(entries) >= 64 || total > 512*1024 {
				return errors.New("publishing would exceed project retrieval limits; archive or split knowledge first")
			}
			f, err := root.OpenFile(name, os.O_CREATE|os.O_EXCL|os.O_WRONLY, 0600)
			if err != nil {
				return err
			}
			_, writeErr := io.WriteString(f, content)
			syncErr := f.Sync()
			closeErr = f.Close()
			if err := errors.Join(writeErr, syncErr, closeErr); err != nil {
				return errors.Join(err, root.Remove(name))
			}
		}
		if c.State == "published" {
			return nil
		}
		c.State, c.PublishedFile = "published", name
		if err := qaPut(tx, "qa_candidates", c.ID, c); err != nil {
			return err
		}
		event := "human_publish"
		if c.Reviewer == "ai" {
			event = "ai_publish"
		}
		return qaEvent(tx, event, c)
	})
	return name, err
}

func ReadQAMetrics(sessionDir string) (QAMetrics, error) {
	empty := QAMetrics{Cases: map[string]int{}, Candidates: map[string]int{}}
	path := filepath.Join(sessionDir, "qa.db")
	info, err := os.Lstat(path)
	if errors.Is(err, os.ErrNotExist) {
		return empty, nil
	}
	if err != nil {
		return empty, err
	}
	if !info.Mode().IsRegular() {
		return empty, errors.New("QA metrics database must be a regular file")
	}
	dsn := url.URL{Scheme: "file", Path: filepath.ToSlash(path)}
	dsn.RawQuery = url.Values{"mode": {"ro"}, "_pragma": {"busy_timeout(5000)"}}.Encode()
	db, err := sql.Open("sqlite", dsn.String())
	if err != nil {
		return empty, err
	}
	defer db.Close()
	tx, err := db.Begin()
	if err != nil {
		return empty, err
	}
	defer tx.Rollback()
	return qaMetrics(tx)
}

func (s *QAStore) Adopt(planID, caseID, receiptID, file, reason string) (QAUse, error) {
	use := QAUse{ID: uuid.NewString(), PlanID: planID, CaseID: caseID, ReceiptID: receiptID, File: file, Reason: reason, Outcome: "unknown"}
	if !qaText(reason, 2048) {
		return use, errors.New("adoption requires a version/applicability assessment (<=2048 bytes)")
	}
	err := s.transaction(func(tx *sql.Tx) error {
		c, err := qaCase(tx, planID, caseID)
		if err != nil {
			return err
		}
		if c.Status != "running" {
			return errors.New("knowledge adoption requires a running case")
		}
		sources, err := qaLoad[QASource](tx, "SELECT payload FROM qa_sources WHERE id=?", receiptID+":"+file)
		if err != nil {
			return err
		}
		plans, err := qaLoad[QAPlan](tx, "SELECT payload FROM qa_plans WHERE id=?", planID)
		if err != nil {
			return err
		}
		if len(sources) != 1 || len(plans) != 1 || sources[0].Project != plans[0].Project {
			return errors.New("adoption must reference an actually retrieved source from the case's project")
		}
		use.SHA256, use.Attempt = sources[0].SHA256, c.Attempt
		id := planID + ":" + caseID + ":" + fmt.Sprint(c.Attempt) + ":" + file + ":" + use.SHA256
		old, err := qaLoad[QAUse](tx, "SELECT payload FROM qa_uses WHERE id=?", id)
		if err != nil {
			return err
		}
		if len(old) == 1 {
			use = old[0]
			return nil
		}
		if err := qaPut(tx, "qa_uses", id, use); err != nil {
			return err
		}
		return qaEvent(tx, "knowledge_adopted", use)
	})
	return use, err
}

func (s *QAStore) UseOutcome(id, outcome, note string) error {
	if (outcome != "helped" && outcome != "no_effect" && outcome != "blocked") || !qaText(note, 2048) {
		return errors.New("outcome requires helped/no_effect/blocked and a bounded observed-result explanation; it is not causal proof")
	}
	return s.transaction(func(tx *sql.Tx) error {
		rows, err := tx.Query("SELECT id,payload FROM qa_uses WHERE json_extract(payload,'$.id')=?", id)
		if err != nil {
			return err
		}
		var key, payload string
		found := rows.Next()
		if found {
			err = rows.Scan(&key, &payload)
		}
		rowsErr := rows.Err()
		rows.Close()
		if err := errors.Join(err, rowsErr); err != nil {
			return err
		}
		if !found {
			return errors.New("unknown knowledge adoption")
		}
		var use QAUse
		if err := json.Unmarshal([]byte(payload), &use); err != nil {
			return err
		}
		c, err := qaCase(tx, use.PlanID, use.CaseID)
		if err != nil {
			return err
		}
		if c.Status == "pending" || c.Status == "running" || c.Status == "interrupted" || c.Attempt != use.Attempt {
			return errors.New("record reuse outcome only after the adopted case attempt has a result")
		}
		if use.Outcome != "unknown" {
			return errors.New("reuse outcome is already recorded; history is immutable")
		}
		use.Outcome, use.OutcomeNote = outcome, note
		if err := qaPut(tx, "qa_uses", key, use); err != nil {
			return err
		}
		return qaEvent(tx, "reuse_outcome_reported", use)
	})
}
