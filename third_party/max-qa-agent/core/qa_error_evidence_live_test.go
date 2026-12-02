package core

import (
	"database/sql"
	"encoding/json"
	"os"
	"path/filepath"
	"testing"
)

func TestErrorEvidenceReadOnlyHistoricalReceipt(t *testing.T) {
	dir, id := os.Getenv("MAX_QA_EVIDENCE_SESSION"), os.Getenv("MAX_QA_EVIDENCE_RECEIPT")
	if dir == "" || id == "" {
		t.Skip("set MAX_QA_EVIDENCE_SESSION and MAX_QA_EVIDENCE_RECEIPT for offline verification")
	}
	ledger, err := sql.Open("sqlite", "file:"+filepath.Join(dir, "qa.db")+"?mode=ro")
	if err != nil {
		t.Fatal(err)
	}
	defer ledger.Close()
	history, err := sql.Open("sqlite", "file:"+filepath.Join(dir, "context.db")+"?mode=ro")
	if err != nil {
		t.Fatal(err)
	}
	defer history.Close()
	var raw string
	if err := ledger.QueryRow("SELECT payload FROM qa_receipts WHERE id=?", id).Scan(&raw); err != nil {
		t.Fatal(err)
	}
	var receipt QAReceipt
	if err := json.Unmarshal([]byte(raw), &receipt); err != nil {
		t.Fatal(err)
	}
	if receipt.Status != "error" {
		t.Fatal("historical receipt is not a failed tool call")
	}
	var text string
	if err := history.QueryRow(`SELECT json_extract(message,'$.content') FROM history
		WHERE role='tool' AND json_extract(message,'$.tool_call_id')=?`, receipt.CallID).Scan(&text); err != nil {
		t.Fatal(err)
	}
	q := &QATool{}
	if _, ok := q.verifiedErrorEvidence(text, receipt); !ok {
		t.Fatal("historical error and tool output do not match their recorded digests")
	}
}
