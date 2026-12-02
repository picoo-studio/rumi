package logviewer

import (
	"context"
	"database/sql"
	"encoding/json"
	"fmt"
	"math"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

const developerMessage = `{"role":"developer","content":"rules"}`
const userMessage = `{"role":"user","content":"investigate"}`
const workMessage = `{"role":"assistant","tool_calls":[{"id":"work-1","type":"function","function":{"name":"work.run","arguments":"{}"}}]}`
const workResult = `{"role":"tool","tool_call_id":"work-1","content":"done"}`
const compactMessage = `{"role":"assistant","tool_calls":[{"id":"compact-1","type":"function","function":{"name":"context.maintain","arguments":"{\"actions\":[{\"op\":\"append\",\"content\":\"保留进展\"}],\"continuation\":\"保留进展，继续\"}"}}]}`
const compactResult = `{"role":"tool","tool_call_id":"compact-1","content":"保留进展，继续"}`

func requestJSON(messages ...string) string {
	return `{"model":"test-model","messages":[` + strings.Join(messages, ",") + `],"tools":[]}`
}

func responseJSON(message string, usage bool) string {
	value := `{"choices":[{"index":0,"finish_reason":"tool_calls","message":` + message + `}],"usage":`
	if usage {
		return value + `{"prompt_tokens":100,"completion_tokens":5,"total_tokens":105}}`
	}
	return value + `{"prompt_tokens":0,"completion_tokens":0,"total_tokens":0}}`
}

func toolCallMessage(t *testing.T, calls ...ToolCall) string {
	t.Helper()
	items := make([]map[string]any, 0, len(calls))
	for _, call := range calls {
		items = append(items, map[string]any{
			"id": call.ID, "type": "function",
			"function": map[string]string{"name": call.Name, "arguments": call.Arguments},
		})
	}
	raw, err := json.Marshal(map[string]any{"role": "assistant", "tool_calls": items})
	if err != nil {
		t.Fatal(err)
	}
	return string(raw)
}

func toolResultMessage(t *testing.T, callID, content string) string {
	t.Helper()
	raw, err := json.Marshal(map[string]string{"role": "tool", "tool_call_id": callID, "content": content})
	if err != nil {
		t.Fatal(err)
	}
	return string(raw)
}

type fixture struct {
	root    string
	session string
	db      *sql.DB
	inline  bool
}

func newFixture(t *testing.T, inline bool) fixture {
	t.Helper()
	root := t.TempDir()
	session := filepath.Join(root, "session_fixture")
	if err := os.MkdirAll(session, 0755); err != nil {
		t.Fatal(err)
	}
	db := testDB(t, filepath.Join(session, "model_logs.db"))
	fields := "request TEXT, response TEXT, request_time DATETIME, response_time DATETIME"
	if !inline {
		if err := os.Mkdir(filepath.Join(session, "model"), 0755); err != nil {
			t.Fatal(err)
		}
		fields = "inputPath TEXT, outputPath TEXT"
	}
	if _, err := db.Exec("CREATE TABLE model_logs (id INTEGER PRIMARY KEY, timestamp DATETIME, " + fields + ")"); err != nil {
		t.Fatal(err)
	}
	return fixture{root: root, session: session, db: db, inline: inline}
}

func testDB(t *testing.T, path string) *sql.DB {
	t.Helper()
	db, err := sql.Open("sqlite", path)
	if err != nil {
		t.Fatal(err)
	}
	db.SetMaxOpenConns(1)
	t.Cleanup(func() {
		if err := db.Close(); err != nil {
			t.Error(err)
		}
	})
	return db
}

func (f fixture) add(t *testing.T, id int64, request, response string) {
	t.Helper()
	first, second := request, response
	columns := "request, response"
	if !f.inline {
		first, second = fmt.Sprintf("log_i_%d", id), fmt.Sprintf("log_o_%d", id)
		for name, data := range map[string]string{first: request, second: response} {
			if err := os.WriteFile(filepath.Join(f.session, "model", name), []byte(data), 0600); err != nil {
				t.Fatal(err)
			}
		}
		columns = "inputPath, outputPath"
	}
	if _, err := f.db.Exec("INSERT INTO model_logs (id, timestamp, "+columns+") VALUES (?, ?, ?, ?)",
		id, "2026-10-23 07:00:00", first, second); err != nil {
		t.Fatal(err)
	}
}

func fixtureStore(t *testing.T, root string) *Store {
	t.Helper()
	store, err := NewStore(root)
	if err != nil {
		t.Fatal(err)
	}
	return store
}

func TestStoreBothLogFormats(t *testing.T) {
	for _, inline := range []bool{false, true} {
		t.Run(fmt.Sprintf("inline=%v", inline), func(t *testing.T) {
			f := newFixture(t, inline)
			f.add(t, 1, requestJSON(developerMessage, userMessage), responseJSON(workMessage, false))
			f.add(t, 3, requestJSON(developerMessage, userMessage, workMessage, workResult), responseJSON(compactMessage, true))
			f.add(t, 7, requestJSON(developerMessage, userMessage, compactMessage, compactResult), responseJSON(`{"role":"assistant","content":"finished"}`, false))
			store := fixtureStore(t, f.root)
			overview, err := store.Overview(context.Background(), "session_fixture")
			if err != nil {
				t.Fatal(err)
			}
			if overview.Stats.Rounds != 3 || overview.Stats.Compactions != 1 || overview.Stats.RemovedMessages != 2 ||
				overview.Stats.PeakMessages != 4 || overview.Stats.ReportedUsageRounds != 1 ||
				overview.Stats.InputTokens != 100 || overview.Stats.OutputTokens != 5 {
				t.Fatalf("unexpected statistics: %+v", overview.Stats)
			}
			if overview.Rounds[0].Usage != nil || overview.Rounds[0].Change != nil ||
				!overview.Rounds[1].CompactionRequested || overview.Rounds[1].Change.Removed != 0 {
				t.Fatalf("triggering compact is not yet proof of compaction: %+v", overview.Rounds)
			}
			if overview.Rounds[0].Timestamp != "2026-10-23T07:00:00Z" || len(overview.Warnings) != 2 {
				t.Fatalf("unexpected timestamp or missing companion warnings: %+v", overview)
			}
			detail, err := store.Round(context.Background(), "session_fixture", 7)
			if err != nil {
				t.Fatal(err)
			}
			change := detail.Change
			if change == nil || change.PreviousID != 3 || change.PreviousMessages != 4 || change.CurrentMessages != 4 ||
				change.Removed != 2 || change.Added != 2 || change.Retained != 2 || !change.Confirmed ||
				len(change.RemovedMessages) != 2 {
				t.Fatalf("incorrect compaction detail: %+v", change)
			}
			if change.BeforeChars-change.RemovedChars+change.AddedChars != change.AfterChars ||
				change.Retained+change.Added != change.CurrentMessages ||
				change.Retained+change.Removed != change.PreviousMessages {
				t.Fatalf("change accounting does not balance: %+v", change)
			}
			if detail.Messages[0].Role != "developer" || detail.Messages[0].Status != "retained" ||
				detail.Messages[1].Role != "user" || detail.Messages[1].Status != "retained" ||
				detail.Messages[2].Status != "added" || detail.Messages[3].Content != "保留进展，继续" ||
				detail.Messages[3].Status != "added" || detail.Responses[0].Content != "finished" {
				t.Fatalf("incorrect message rendering data: %+v", detail)
			}
			if detail.Request != requestJSON(developerMessage, userMessage, compactMessage, compactResult) {
				t.Fatal("raw request must be preserved exactly")
			}
			db, _, err := openModelDB(context.Background(), overview.Session)
			if err != nil {
				t.Fatal(err)
			}
			defer db.Close()
			if _, err := db.Exec("DELETE FROM model_logs"); err == nil {
				t.Fatal("viewer database connection must reject writes")
			}
		})
	}
}

func TestMaintenanceCompactionBothLogFormats(t *testing.T) {
	for _, inline := range []bool{false, true} {
		for _, tt := range []struct {
			name      string
			arguments string
			actions   int
		}{
			{"batch", `{"actions":[{"op":"append","content":"saved work"},{"op":"update","id":1,"content":"replacement"},{"op":"delete","id":2}],"continuation":"continue from saved work"}`, 3},
			{"omitted actions", `{"continuation":"continue from saved work"}`, 0},
			{"null actions", `{"actions":null,"continuation":"continue from saved work"}`, 0},
			{"empty actions", `{"actions":[],"continuation":"continue from saved work"}`, 0},
		} {
			t.Run(fmt.Sprintf("inline=%v/%s", inline, tt.name), func(t *testing.T) {
				f := newFixture(t, inline)
				call := ToolCall{ID: "memory-1", Name: "context.maintain", Arguments: tt.arguments}
				message := toolCallMessage(t, call)
				result := toolResultMessage(t, call.ID, "continue from saved work")
				f.add(t, 1, requestJSON(developerMessage, userMessage, workMessage, workResult), responseJSON(message, false))
				f.add(t, 2, requestJSON(developerMessage, userMessage, message, result), responseJSON(`{"role":"assistant","content":"done"}`, false))
				store := fixtureStore(t, f.root)
				overview, err := store.Overview(context.Background(), "session_fixture")
				if err != nil {
					t.Fatal(err)
				}
				trigger := overview.Rounds[0]
				if !trigger.CompactionRequested || len(trigger.CompactionTools) != 1 || trigger.CompactionTools[0] != call.Name ||
					overview.Stats.Compactions != 1 || overview.Stats.RemovedMessages != 2 || !overview.Rounds[1].Change.Confirmed {
					t.Fatalf("maintenance must request compaction: %+v", overview)
				}
				detail, err := store.Round(context.Background(), "session_fixture", 2)
				if err != nil {
					t.Fatal(err)
				}
				if detail.Change == nil || len(detail.Change.Compactions) != 1 {
					t.Fatalf("missing compaction evidence: %+v", detail.Change)
				}
				evidence := detail.Change.Compactions[0]
				if evidence.ToolName != call.Name || evidence.Arguments != call.Arguments || evidence.CallID != call.ID ||
					evidence.Status != "confirmed" || len(evidence.Results) != 1 || evidence.Results[0].Content != "continue from saved work" ||
					evidence.Actions == nil || len(evidence.Actions) != tt.actions || evidence.ArgumentsError != "" {
					t.Fatalf("memory operation, parameters and returned continuation must be preserved: %+v", evidence)
				}
				if tt.actions == 3 && (evidence.Actions[0].Op != "append" || evidence.Actions[0].Content != "saved work" ||
					evidence.Actions[1].Op != "update" || evidence.Actions[1].ID != 1 || evidence.Actions[1].Content != "replacement" ||
					evidence.Actions[2].Op != "delete" || evidence.Actions[2].ID != 2) {
					t.Fatalf("batch action order and fields must be preserved: %+v", evidence.Actions)
				}
				source, err := store.Round(context.Background(), "session_fixture", 1)
				if err != nil || len(source.Executions) != 1 || source.Executions[0].Status != "returned" {
					t.Fatalf("tool execution and compaction evidence must agree: %+v, %v", source, err)
				}
			})
		}
	}
}

func TestMaintenanceRetainsLatestUser(t *testing.T) {
	f := newFixture(t, true)
	olderUser := `{"role":"user","content":"earlier task"}`
	trailingAssistant := `{"role":"assistant","content":"analysis after latest user"}`
	f.add(t, 1, requestJSON(developerMessage, olderUser, workMessage, workResult, userMessage, trailingAssistant), responseJSON(compactMessage, false))
	f.add(t, 2, requestJSON(developerMessage, userMessage, compactMessage, compactResult), responseJSON(`{"role":"assistant","content":"continued"}`, false))
	detail, err := fixtureStore(t, f.root).Round(context.Background(), "session_fixture", 2)
	if err != nil {
		t.Fatal(err)
	}
	change := detail.Change
	if change == nil || !change.Confirmed || change.Removed != 4 || change.Retained != 2 || change.Added != 2 {
		t.Fatalf("first message and latest user must remain: %+v", change)
	}
	if detail.Messages[0].Status != "retained" || detail.Messages[1].Status != "retained" ||
		string(detail.Messages[1].Raw) != userMessage || detail.Messages[2].Role != "assistant" ||
		detail.Messages[2].Status != "added" {
		t.Fatalf("latest user and calling assistant are missing: %+v", detail.Messages)
	}
	removedOlderUser := false
	for _, message := range change.RemovedMessages {
		if string(message.Raw) == userMessage {
			t.Fatal("latest user must not be listed as removed")
		}
		removedOlderUser = removedOlderUser || string(message.Raw) == olderUser
	}
	if !removedOlderUser {
		t.Fatal("earlier user messages still participate in compaction")
	}
}

func TestMaintenanceBatchRejection(t *testing.T) {
	f := newFixture(t, true)
	call := ToolCall{ID: "maintain-1", Name: "context.maintain", Arguments: `{"actions":[{"op":"append","content":"must not persist"},{"op":"update","id":999,"content":"missing"}],"continuation":"continue"}`}
	caller := toolCallMessage(t, call)
	rejection := "工作记录维护遇到了一些错误：\r\n第2条操作（op=update，id=999）无效：该ID不在当前有效工作记录中，请先调用 context.readAllMemory 确认ID\r\n工作记录维护与上下文裁剪未执行！"
	result := toolResultMessage(t, call.ID, rejection)
	f.add(t, 1, requestJSON(developerMessage, userMessage, workMessage, workResult), responseJSON(caller, false))
	f.add(t, 2, requestJSON(developerMessage, userMessage, workMessage, workResult, caller, result), responseJSON(`{"role":"assistant","content":"retry"}`, false))
	store := fixtureStore(t, f.root)
	source, err := store.Round(context.Background(), "session_fixture", 1)
	if err != nil {
		t.Fatal(err)
	}
	if len(source.Executions) != 1 || source.Executions[0].Status != "error" ||
		!strings.Contains(source.Executions[0].Note, "整批") || source.Executions[0].Results[0].Content != rejection {
		t.Fatalf("non-error-prefixed rejection must remain an execution failure: %+v", source.Executions)
	}
	detail, err := store.Round(context.Background(), "session_fixture", 2)
	if err != nil {
		t.Fatal(err)
	}
	if detail.Change == nil || detail.Change.Confirmed || detail.Change.Removed != 0 || len(detail.Change.Compactions) != 1 {
		t.Fatalf("a rejected batch must not fabricate removal: %+v", detail.Change)
	}
	evidence := detail.Change.Compactions[0]
	if evidence.Status != "failed" || evidence.ArgumentsError != "" || len(evidence.Actions) != 2 ||
		evidence.Arguments != call.Arguments || evidence.Results[0].Content != rejection {
		t.Fatalf("historical ID validity comes from the rejection, not current memory state: %+v", evidence)
	}
}

func TestMaintenanceCompactionRecognition(t *testing.T) {
	for _, tt := range []struct {
		name      string
		tool      string
		arguments string
		requested bool
	}{
		{"batch", "context.maintain", `{"actions":[{"op":"append","content":"saved"}],"continuation":"next"}`, true},
		{"only compaction", "context.maintain", `{"continuation":"next"}`, true},
		{"missing continuation still requests execution", "context.maintain", `{}`, true},
		{"malformed arguments still request execution", "context.maintain", `{`, true},
		{"removed append tool is not a trigger", "context.appendMemory", `{"content":"saved","continuation":"next"}`, false},
		{"removed update tool is not a trigger", "context.updateMemory", `{"id":1,"content":"saved","continuation":"next"}`, false},
		{"removed delete tool is not a trigger", "context.deleteMemory", `{"id":1,"continuation":"next"}`, false},
		{"removed compact tool is not a trigger", "context.compact", `{"continuation":"next"}`, false},
		{"read is not a trigger", "context.readAllMemory", `{"continuation":"next"}`, false},
		{"unrelated namespace", "other.maintain", `{"continuation":"next"}`, false},
	} {
		t.Run(tt.name, func(t *testing.T) {
			request := requestJSON(developerMessage, userMessage)
			call := ToolCall{ID: "memory-1", Name: tt.tool, Arguments: tt.arguments}
			parsed := parseRound(Session{}, logRow{
				id: 1, request: sql.NullString{String: request, Valid: true},
				response: sql.NullString{String: responseJSON(toolCallMessage(t, call), false), Valid: true},
			}, true)
			if parsed.summary.CompactionRequested != tt.requested {
				t.Fatalf("incorrect compaction recognition: %+v", parsed.summary)
			}
			if tt.requested && (len(parsed.summary.CompactionTools) != 1 || parsed.summary.CompactionTools[0] != tt.tool) {
				t.Fatalf("missing actual triggering tool name: %+v", parsed.summary)
			}
			if !tt.requested && len(parsed.summary.CompactionTools) != 0 {
				t.Fatalf("only current maintenance may request compaction: %+v", parsed.summary)
			}
		})
	}
}

func TestCompactionUsesFirstChoicePosition(t *testing.T) {
	memoryCall := toolCallMessage(t, ToolCall{ID: "memory-1", Name: "context.maintain", Arguments: `{"continuation":"next"}`})
	for _, tt := range []struct {
		name      string
		first     string
		second    string
		requested bool
	}{
		{"first position with nonzero index", memoryCall, workMessage, true},
		{"alternative with index zero", workMessage, memoryCall, false},
		{"broken first choice does not promote alternative", `{"role":42}`, memoryCall, false},
	} {
		t.Run(tt.name, func(t *testing.T) {
			parsed := &parsedRound{}
			response := fmt.Sprintf(`{"choices":[{"index":7,"message":%s},{"index":0,"message":%s}]}`, tt.first, tt.second)
			err := parsed.parseResponse(response)
			if (err != nil) != strings.HasPrefix(tt.name, "broken") || parsed.summary.CompactionRequested != tt.requested {
				t.Fatalf("only the first array entry may request compaction: %+v, %v", parsed.summary, err)
			}
		})
	}
}

func TestMissingAndMalformedPayloadsRemainVisible(t *testing.T) {
	f := newFixture(t, true)
	f.add(t, 1, "{", responseJSON(`{"role":"assistant","content":"ok"}`, false))
	f.add(t, 2, requestJSON(developerMessage), "not JSON")
	f.add(t, 3, `{"messages":null}`, `{"choices":[]}`)
	store := fixtureStore(t, f.root)
	overview, err := store.Overview(context.Background(), "session_fixture")
	if err != nil {
		t.Fatal(err)
	}

	if len(overview.Rounds) != 3 || overview.Stats.ErroredRounds != 3 {
		t.Fatalf("broken logs must not be skipped: %+v", overview.Stats)
	}
	for _, round := range overview.Rounds {
		if round.Error == "" || round.Change != nil {
			t.Fatalf("must surface errors and not infer from invalid baselines: %+v", round)
		}
	}
	detail, err := store.Round(context.Background(), "session_fixture", 2)
	if err != nil {
		t.Fatal(err)
	}
	if len(detail.Messages) != 1 || detail.Response != "not JSON" || detail.Change != nil {
		t.Fatalf("valid request and malformed raw response must still be available: %+v", detail)
	}
	if _, err := json.Marshal(detail); err != nil {
		t.Fatalf("malformed raw payload must not break API JSON: %v", err)
	}
}

func TestInlineBlobPayloads(t *testing.T) {
	f := newFixture(t, true)
	request := requestJSON(developerMessage, userMessage)
	response := responseJSON(workMessage, false)
	if _, err := f.db.Exec("INSERT INTO model_logs (id, timestamp, request, response) VALUES (1, ?, ?, ?)", "2026-10-23 07:00:00",
		[]byte(request), []byte(response)); err != nil {
		t.Fatal(err)
	}
	store := fixtureStore(t, f.root)
	detail, err := store.Round(context.Background(), "session_fixture", 1)
	if err != nil || detail.Round.Error != "" || detail.Request != request || detail.Response != response {
		t.Fatalf("model.go writes byte payloads; BLOBs must work: %+v, %v", detail, err)
	}
}

func TestRequestTiming(t *testing.T) {
	start := time.Date(2026, 11, 2, 15, 0, 0, 123456000, time.FixedZone("CST", 8*60*60))
	for _, tt := range []struct {
		name                      string
		request, response         any
		wantRequest, wantResponse string
		known                     bool
		millis                    float64
		problem                   string
	}{
		{
			name: "Go time values", request: start, response: start.Add(1500*time.Millisecond + 789*time.Microsecond),
			wantRequest: "2026-11-02T07:00:00.123456Z", wantResponse: "2026-11-02T07:00:01.624245Z",
			known: true, millis: 1500.789,
		},
		{
			name: "actual SQLite offsets", request: "2026-11-02 15:29:00.213747+08:00", response: "2026-11-02 15:29:03.817566+08:00",
			wantRequest: "2026-11-02T07:29:00.213747Z", wantResponse: "2026-11-02T07:29:03.817566Z",
			known: true, millis: 3603.819,
		},
		{
			name: "UTC fractional seconds", request: "2026-11-02 07:00:00.123456789", response: "2026-11-02 07:00:01.123456790",
			wantRequest: "2026-11-02T07:00:00.123456789Z", wantResponse: "2026-11-02T07:00:01.12345679Z",
			known: true, millis: 1000.000001,
		},
		{
			name: "different offsets", request: "2026-11-02T15:00:00+08:00", response: "2026-11-02T07:00:02.5Z",
			wantRequest: "2026-11-02T07:00:00Z", wantResponse: "2026-11-02T07:00:02.5Z",
			known: true, millis: 2500,
		},
		{
			name: "real zero", request: "2026-11-02 07:00:00", response: "2026-11-02 07:00:00",
			wantRequest: "2026-11-02T07:00:00Z", wantResponse: "2026-11-02T07:00:00Z", known: true,
		},
		{
			name: "one nanosecond from Unix epoch", request: "1970-01-01T00:00:00Z", response: "1970-01-01T00:00:00.000000001Z",
			wantRequest: "1970-01-01T00:00:00Z", wantResponse: "1970-01-01T00:00:00.000000001Z",
			known: true, millis: .000001,
		},
		{name: "both unrecorded"},
		{
			name: "missing request", response: "2026-11-02 07:00:01",
			wantResponse: "2026-11-02T07:00:01Z", problem: "must both be recorded",
		},
		{
			name: "missing response", request: "2026-11-02 07:00:00",
			wantRequest: "2026-11-02T07:00:00Z", problem: "must both be recorded",
		},
		{
			name: "invalid request preserved", request: "broken-start", response: "2026-11-02 07:00:01",
			wantRequest: "broken-start", wantResponse: "2026-11-02T07:00:01Z", problem: "request_time: invalid timestamp",
		},
		{
			name: "invalid response preserved", request: "2026-11-02 07:00:00", response: "broken-end",
			wantRequest: "2026-11-02T07:00:00Z", wantResponse: "broken-end", problem: "response_time: invalid timestamp",
		},
		{
			name: "empty is not NULL", request: "", response: "2026-11-02 07:00:01",
			wantResponse: "2026-11-02T07:00:01Z", problem: "request_time: invalid timestamp",
		},
		{
			name: "clock moved backwards", request: "2026-11-02 07:00:02", response: "2026-11-02 07:00:01",
			wantRequest: "2026-11-02T07:00:02Z", wantResponse: "2026-11-02T07:00:01Z", problem: "response_time precedes request_time",
		},
	} {
		t.Run(tt.name, func(t *testing.T) {
			f := newFixture(t, true)
			if _, err := os.Stat(filepath.Join(f.session, "model")); !os.IsNotExist(err) {
				t.Fatalf("current SQLite sessions must work without a model directory: %v", err)
			}
			request, response := requestJSON(developerMessage), responseJSON(workMessage, false)
			f.add(t, 1, request, response)
			if _, err := f.db.Exec("UPDATE model_logs SET request_time = ?, response_time = ? WHERE id = 1", tt.request, tt.response); err != nil {
				t.Fatal(err)
			}
			store := fixtureStore(t, f.root)
			overview, err := store.Overview(context.Background(), "session_fixture")
			if err != nil {
				t.Fatal(err)
			}
			detail, err := store.Round(context.Background(), "session_fixture", 1)
			if err != nil {
				t.Fatal(err)
			}
			database, err := filepath.EvalSymlinks(filepath.Join(f.session, "model_logs.db"))
			if err != nil {
				t.Fatal(err)
			}
			if detail.Source.Database != database {
				t.Fatalf("incorrect source database: got %q, want %q", detail.Source.Database, database)
			}
			if detail.Request != request || detail.Response != response {
				t.Fatal("timing must not hide or change the original payloads")
			}
			for _, got := range []RoundSummary{overview.Rounds[0], detail.Round} {
				if tt.known {
					if got.RTMillis == nil {
						t.Fatalf("RT must be recorded: want %v ms", tt.millis)
					}
					if math.Abs(*got.RTMillis-tt.millis) > 1e-9 {
						t.Fatalf("RT must retain fractional milliseconds: got %v, want %v", *got.RTMillis, tt.millis)
					}
				} else if got.RTMillis != nil {
					t.Fatalf("unavailable RT must be null, not zero or negative: %v", *got.RTMillis)
				}
				if tt.problem == "" && got.Error != "" || tt.problem != "" && !strings.Contains(got.Error, tt.problem) {
					t.Fatalf("incorrect timing problem: %q, want %q", got.Error, tt.problem)
				}
				for _, field := range []struct {
					name     string
					recorded bool
					got      *string
					want     string
				}{
					{"request_time", tt.request != nil, got.RequestTime, tt.wantRequest},
					{"response_time", tt.response != nil, got.ResponseTime, tt.wantResponse},
				} {
					if field.recorded && (field.got == nil || *field.got != field.want) ||
						!field.recorded && field.got != nil {
						t.Fatalf("%s not preserved or normalized correctly: got %v, want %q (recorded %v)", field.name, field.got, field.want, field.recorded)
					}
				}
			}
		})
	}
}

func TestBrokenCompanionDatabasesProduceWarnings(t *testing.T) {
	f := newFixture(t, true)
	f.add(t, 1, requestJSON(developerMessage), responseJSON(workMessage, false))
	for _, name := range []string{"context.db", "memory.db"} {
		if err := os.WriteFile(filepath.Join(f.session, name), []byte("not a database"), 0600); err != nil {
			t.Fatal(err)
		}
	}
	store := fixtureStore(t, f.root)
	overview, err := store.Overview(context.Background(), "session_fixture")
	if err != nil {
		t.Fatal(err)
	}
	if len(overview.Rounds) != 1 || len(overview.Warnings) != 2 ||
		!strings.Contains(overview.Warnings[0], "context.db:") ||
		!strings.Contains(overview.Warnings[1], "memory.db:") {
		t.Fatalf("companion failures must be explicit without hiding valid model logs: %+v", overview)
	}
}

func TestCacheRefreshesForNewLogsAndRepairedFiles(t *testing.T) {
	for _, inline := range []bool{false, true} {
		t.Run(fmt.Sprintf("inline=%v", inline), func(t *testing.T) {
			f := newFixture(t, inline)
			f.add(t, 1, requestJSON(developerMessage), responseJSON(workMessage, false))
			if !inline {
				if err := os.Remove(filepath.Join(f.session, "model", "log_i_1")); err != nil {
					t.Fatal(err)
				}
			}
			store := fixtureStore(t, f.root)
			before, err := store.Overview(context.Background(), "session_fixture")
			if err != nil {
				t.Fatal(err)
			}
			if !inline {
				if before.Rounds[0].Error == "" {
					t.Fatal("missing file must produce a visible error")
				}
				if err := os.WriteFile(filepath.Join(f.session, "model", "log_i_1"), []byte(requestJSON(developerMessage)), 0600); err != nil {
					t.Fatal(err)
				}
				repaired, err := store.Overview(context.Background(), "session_fixture")
				if err != nil {
					t.Fatal(err)
				}
				if repaired.Rounds[0].Error != "" || repaired.Rounds[0].MessageCount != 1 {
					t.Fatalf("repair did not invalidate file cache: %+v", repaired.Rounds[0])
				}
			}
			f.add(t, 2, requestJSON(developerMessage, userMessage), responseJSON(workMessage, false))
			after, err := store.Overview(context.Background(), "session_fixture")
			if err != nil {
				t.Fatal(err)
			}
			if after.Stats.Rounds != 2 || len(before.Rounds) != 1 {
				t.Fatalf("new log did not invalidate cache: before %d, after %d", before.Stats.Rounds, after.Stats.Rounds)
			}
		})
	}
}

func TestWALCacheInvalidation(t *testing.T) {
	f := newFixture(t, true)
	if _, err := f.db.Exec("PRAGMA journal_mode=WAL"); err != nil {
		t.Fatal(err)
	}
	f.add(t, 1, requestJSON(developerMessage), responseJSON(workMessage, false))
	store := fixtureStore(t, f.root)
	if _, err := store.Overview(context.Background(), "session_fixture"); err != nil {
		t.Fatal(err)
	}
	f.add(t, 2, requestJSON(developerMessage, userMessage), responseJSON(workMessage, false))
	overview, err := store.Overview(context.Background(), "session_fixture")
	if err != nil {
		t.Fatal(err)
	}
	if overview.Stats.Rounds != 2 {
		t.Fatalf("WAL append must invalidate cache: %+v", overview.Stats)
	}
	if _, err := f.db.Exec("UPDATE model_logs SET request_time = '2026-11-02 07:00:00', response_time = '2026-11-02 07:00:02.5' WHERE id = 2"); err != nil {
		t.Fatal(err)
	}
	updated, err := store.Overview(context.Background(), "session_fixture")
	if err != nil || updated.Rounds[1].RTMillis == nil || *updated.Rounds[1].RTMillis != 2500 {
		t.Fatalf("timing updates in the session-root WAL must invalidate the cache: %+v, %v", updated, err)
	}
}

func TestContextDatabaseWALCacheInvalidation(t *testing.T) {
	f := newFixture(t, true)
	f.add(t, 1, requestJSON(developerMessage), responseJSON(workMessage, false))
	history := testDB(t, filepath.Join(f.session, "context.db"))
	if _, err := history.Exec("PRAGMA journal_mode=WAL; CREATE TABLE history (role TEXT, removed BOOLEAN); INSERT INTO history VALUES ('user', 0)"); err != nil {
		t.Fatal(err)
	}
	store := fixtureStore(t, f.root)
	before, err := store.Overview(context.Background(), "session_fixture")
	if err != nil || !before.History.Available || before.History.Active != 1 {
		t.Fatalf("current context.db must be read: %+v, %v", before, err)
	}
	if _, err := history.Exec("UPDATE history SET removed = 1"); err != nil {
		t.Fatal(err)
	}
	after, err := store.Overview(context.Background(), "session_fixture")
	if err != nil || after.History.Active != 0 || after.History.Removed != 1 || before.History.Active != 1 {
		t.Fatalf("context.db WAL updates must refresh persisted state: %+v, %v", after, err)
	}
}

func TestCompanionStateAndSessionMetadata(t *testing.T) {
	f := newFixture(t, true)
	f.add(t, 1, requestJSON(developerMessage, userMessage), responseJSON(workMessage, false))
	index := testDB(t, filepath.Join(f.root, "sessions.db"))
	if _, err := index.Exec("CREATE TABLE sessions (id INTEGER, name TEXT, path TEXT); INSERT INTO sessions VALUES (1, '示例会话', '/old/location/session_fixture')"); err != nil {
		t.Fatal(err)
	}
	history := testDB(t, filepath.Join(f.session, "context.db"))
	if _, err := history.Exec("CREATE TABLE history (role TEXT, removed BOOLEAN); INSERT INTO history VALUES ('developer', 0), ('user', 1), ('tool', 1)"); err != nil {
		t.Fatal(err)
	}
	memory := testDB(t, filepath.Join(f.session, "memory.db"))
	if _, err := memory.Exec("CREATE TABLE memory (id INTEGER, content TEXT, updated_at TEXT, removed BOOLEAN, messages TEXT); INSERT INTO memory VALUES (1, '进展', '2026-10-23T15:00:00+08:00', 0, '[{\"role\":\"user\",\"content\":\"任务\"}]'), (2, '过期', '2026-10-23T15:01:00+08:00', 1, NULL)"); err != nil {
		t.Fatal(err)
	}
	store := fixtureStore(t, f.root)
	overview, err := store.Overview(context.Background(), "session_fixture")
	if err != nil {
		t.Fatal(err)
	}
	if overview.Session.Name != "示例会话" || !overview.History.Available ||
		overview.History.Active != 1 || overview.History.Removed != 2 ||
		len(overview.Memories) != 2 || !overview.Memories[1].Removed || len(overview.Warnings) != 0 {
		t.Fatalf("incorrect companion state: %+v", overview)
	}
	if overview.Memories[0].Messages == nil || !strings.Contains(*overview.Memories[0].Messages, "任务") ||
		overview.Memories[1].Messages != nil {
		t.Fatalf("archived memory messages and NULL must remain distinguishable: %+v", overview.Memories)
	}
	if overview.Rounds[0].Change != nil || overview.Stats.Compactions != 0 {
		t.Fatal("current persisted removed flags must not fabricate historical compaction events")
	}
	direct := fixtureStore(t, f.session)
	sessions, err := direct.Sessions(context.Background())
	if err != nil || len(sessions) != 1 || sessions[0].ID != "session_fixture" {
		t.Fatalf("single-session roots must work: %+v, %v", sessions, err)
	}
}

func TestLegacyRelocationAndSymlinkBoundary(t *testing.T) {
	f := newFixture(t, false)
	f.add(t, 1, requestJSON(developerMessage), responseJSON(workMessage, false))
	if _, err := f.db.Exec("UPDATE model_logs SET inputPath = '/old/session/model/log_i_1' WHERE id = 1"); err != nil {
		t.Fatal(err)
	}
	store := fixtureStore(t, f.root)
	detail, err := store.Round(context.Background(), "session_fixture", 1)
	if err != nil || detail.Round.Error != "" {
		t.Fatalf("relocated legacy paths must use the local model directory: %+v, %v", detail, err)
	}
	outside := filepath.Join(t.TempDir(), "outside.json")
	if err := os.WriteFile(outside, []byte(requestJSON(userMessage)), 0600); err != nil {
		t.Fatal(err)
	}
	link := filepath.Join(f.session, "model", "log_i_escape")
	if err := os.Symlink(outside, link); err != nil {
		t.Fatal(err)
	}
	if _, err := f.db.Exec("UPDATE model_logs SET inputPath = 'log_i_escape' WHERE id = 1"); err != nil {
		t.Fatal(err)
	}
	detail, err = store.Round(context.Background(), "session_fixture", 1)
	if err != nil || !strings.Contains(detail.Round.Error, "escapes log root") || len(detail.Messages) != 0 {
		t.Fatalf("must not read JSON outside the chosen session: %+v, %v", detail, err)
	}
}
