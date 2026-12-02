package core

import (
	"database/sql"
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/openai/openai-go/v3"
)

func TestModelCompactionReadOnlyCurrentTurn(t *testing.T) {
	dir := os.Getenv("MAX_QA_COMPACTION_HISTORY_DIR")
	if dir == "" {
		t.Skip("set MAX_QA_COMPACTION_HISTORY_DIR for offline current-turn validation")
	}
	history, err := sql.Open("sqlite", "file:"+filepath.Join(dir, "context.db")+"?mode=ro")
	if err != nil {
		t.Fatal(err)
	}
	defer history.Close()
	rows, err := history.Query(`SELECT id, message, timestamp, removed, role FROM history WHERE removed = 0 ORDER BY id ASC`)
	if err != nil {
		t.Fatal(err)
	}
	var entries []MessageEntry
	for rows.Next() {
		var entry MessageEntry
		var message string
		if err := rows.Scan(&entry.ID, &message, &entry.Timestamp, &entry.Removed, &entry.Role); err != nil {
			t.Fatal(err)
		}
		var value openai.ChatCompletionMessageParamUnion
		if err := json.Unmarshal([]byte(message), &value); err != nil {
			t.Fatal(err)
		}
		entry.Message = Message(value)
		entries = append(entries, entry)
	}
	if err := rows.Err(); err != nil {
		t.Fatal(err)
	}
	rows.Close()
	entries = modelHistory(entries)
	logs, err := sql.Open("sqlite", "file:"+filepath.Join(dir, "model_logs.db")+"?mode=ro")
	if err != nil {
		t.Fatal(err)
	}
	defer logs.Close()
	var raw []byte
	if err := logs.QueryRow("SELECT request FROM model_logs ORDER BY id DESC LIMIT 1").Scan(&raw); err != nil {
		t.Fatal(err)
	}
	var recorded struct {
		Model string                                `json:"model"`
		Tools []openai.ChatCompletionToolUnionParam `json:"tools"`
	}
	if err := json.Unmarshal(raw, &recorded); err != nil {
		t.Fatal(err)
	}
	tools := make([]ToolDefinition, len(recorded.Tools))
	for i, tool := range recorded.Tools {
		tools[i] = ToolDefinition(tool)
	}
	choice := openai.ChatCompletionToolChoiceOptionUnionParam{}
	snapshot := &Snapshot{message: &entries, tool: &tools, toolChoice: &choice}
	client := &ModelClient{workspace: &Workspace{sessionDir: dir, sessionUserDir: filepath.Join(dir, "user")}}
	var selected []MessageEntry
	var size int
	changed, err := compactModelContext(entries, 655360, func(items []MessageEntry) (int, error) {
		selected = items
		request, err := client.chatRequest(snapshot, recorded.Model, items)
		if err != nil {
			return 0, err
		}
		body, err := request.MarshalJSON()
		size = len(body)
		return size, err
	})
	if err != nil || !changed || size > 655104 {
		t.Fatalf("offline current-turn compaction: changed=%v bytes=%d error=%v", changed, size, err)
	}
	omitted := 0
	for _, entry := range selected {
		if tool := entry.Message.OfTool; tool != nil && strings.Contains(tool.Content.OfString.Value, "省略了本轮较早的页面观察结果") {
			omitted++
		}
	}
	if omitted == 0 {
		t.Fatal("no current-turn snapshots were omitted")
	}
	t.Logf("offline request %d bytes; omitted %d snapshots; no model or device called", size, omitted)
}
