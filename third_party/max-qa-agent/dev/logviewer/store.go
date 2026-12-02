package logviewer

import (
	"bytes"
	"context"
	"crypto/sha256"
	"database/sql"
	"encoding/json"
	"errors"
	"fmt"
	"net/url"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"time"
	"unicode/utf8"

	_ "github.com/glebarez/go-sqlite"
)

var ErrNotFound = errors.New("log not found")

type Session struct {
	ID   string `json:"id"`
	Name string `json:"name"`
	Path string `json:"path"`
}

type Usage struct {
	PromptTokens     int64 `json:"prompt_tokens"`
	CompletionTokens int64 `json:"completion_tokens"`
	TotalTokens      int64 `json:"total_tokens"`
}

type ToolCall struct {
	ID        string `json:"id"`
	Name      string `json:"name"`
	Arguments string `json:"arguments"`
}

type Message struct {
	Index      int             `json:"index"`
	Role       string          `json:"role"`
	Content    string          `json:"content"`
	ToolCallID string          `json:"tool_call_id,omitempty"`
	ToolCalls  []ToolCall      `json:"tool_calls"`
	Characters int             `json:"characters"`
	Status     string          `json:"status,omitempty"`
	Raw        json.RawMessage `json:"raw"`
	key        [32]byte
}

type RoundSummary struct {
	ID                  int64            `json:"id"`
	Timestamp           string           `json:"timestamp"`
	RequestTime         *string          `json:"request_time"`
	ResponseTime        *string          `json:"response_time"`
	RTMillis            *float64         `json:"rt_ms"`
	Model               string           `json:"model"`
	MessageCount        int              `json:"message_count"`
	ContextChars        int              `json:"context_chars"`
	ToolCount           int              `json:"tool_count"`
	ToolCalls           []string         `json:"tool_calls"`
	Preview             string           `json:"preview"`
	FinishReason        string           `json:"finish_reason"`
	ChoiceCount         int              `json:"choice_count"`
	RequestBytes        int              `json:"request_bytes"`
	ResponseBytes       int              `json:"response_bytes"`
	Usage               *Usage           `json:"usage"`
	Tokens              *TokenAccounting `json:"tokens"`
	CompactionRequested bool             `json:"compaction_requested"`
	CompactionTools     []string         `json:"compaction_tools"`
	Change              *ChangeSummary   `json:"change"`
	Error               string           `json:"error,omitempty"`
}

type Statistics struct {
	Rounds              int   `json:"rounds"`
	ToolCalls           int   `json:"tool_calls"`
	Compactions         int   `json:"compactions"`
	RemovedMessages     int   `json:"removed_messages"`
	PeakMessages        int   `json:"peak_messages"`
	PeakChars           int   `json:"peak_chars"`
	InputTokens         int64 `json:"input_tokens"`
	OutputTokens        int64 `json:"output_tokens"`
	ReportedUsageRounds int   `json:"reported_usage_rounds"`
	ErroredRounds       int   `json:"errored_rounds"`
}

type RoleCount struct {
	Role    string `json:"role"`
	Active  int    `json:"active"`
	Removed int    `json:"removed"`
}

type HistoryState struct {
	Available bool        `json:"available"`
	Active    int         `json:"active"`
	Removed   int         `json:"removed"`
	Roles     []RoleCount `json:"roles"`
}

type Memory struct {
	ID        int64   `json:"id"`
	Content   string  `json:"content"`
	UpdatedAt string  `json:"updated_at"`
	Removed   bool    `json:"removed"`
	Messages  *string `json:"messages"`
}

type Choice struct {
	Position     int             `json:"position"`
	Index        *int            `json:"index"`
	FinishReason string          `json:"finish_reason"`
	Message      *Message        `json:"message"`
	Raw          json.RawMessage `json:"raw"`
	Error        string          `json:"error,omitempty"`
}

type ToolExecution struct {
	Call           ToolCall  `json:"call"`
	ChoicePosition int       `json:"choice_position"`
	Status         string    `json:"status"`
	ResultRoundID  *int64    `json:"result_round_id"`
	Results        []Message `json:"results"`
	Note           string    `json:"note,omitempty"`
}

type LogSource struct {
	Storage     string `json:"storage"`
	Database    string `json:"database"`
	RequestRef  string `json:"request_ref,omitempty"`
	ResponseRef string `json:"response_ref,omitempty"`
}

type Overview struct {
	Session    Session        `json:"session"`
	Rounds     []RoundSummary `json:"rounds"`
	Stats      Statistics     `json:"stats"`
	History    HistoryState   `json:"history"`
	Memories   []Memory       `json:"memories"`
	Warnings   []string       `json:"warnings"`
	UpdatedAt  string         `json:"updated_at"`
	searchText map[int64]string
}

type RoundDetail struct {
	Round      RoundSummary    `json:"round"`
	Request    string          `json:"request"`
	Response   string          `json:"response"`
	Messages   []Message       `json:"messages"`
	Responses  []Message       `json:"responses"`
	Choices    []Choice        `json:"choices"`
	Executions []ToolExecution `json:"executions"`
	Source     LogSource       `json:"source"`
	PreviousID *int64          `json:"previous_id"`
	NextID     *int64          `json:"next_id"`
	Change     *ChangeDetail   `json:"change"`
}

type cachedOverview struct {
	stamp string
	data  *Overview
}

type Store struct {
	root  string
	mu    sync.Mutex
	cache map[string]cachedOverview
}

func NewStore(root string) (*Store, error) {
	absolute, err := filepath.Abs(root)
	if err != nil {
		return nil, fmt.Errorf("resolve log root: %w", err)
	}
	resolved, err := filepath.EvalSymlinks(absolute)
	if err != nil {
		return nil, fmt.Errorf("resolve log root: %w", err)
	}
	info, err := os.Stat(resolved)
	if err != nil {
		return nil, fmt.Errorf("stat log root: %w", err)
	}
	if !info.IsDir() {
		return nil, fmt.Errorf("log root is not a directory: %s", resolved)
	}
	return &Store{root: resolved, cache: make(map[string]cachedOverview)}, nil
}

func (s *Store) Sessions(ctx context.Context) ([]Session, error) {
	sessions := make([]Session, 0)
	exists, err := fileExists(filepath.Join(s.root, "model_logs.db"))
	if err != nil {
		return nil, err
	}
	if exists {
		id := filepath.Base(s.root)
		return append(sessions, Session{ID: id, Name: id, Path: s.root}), nil
	}
	names, err := s.sessionNames(ctx)
	if err != nil {
		return nil, err
	}
	entries, err := os.ReadDir(s.root)
	if err != nil {
		return nil, fmt.Errorf("list sessions: %w", err)
	}
	for _, entry := range entries {
		if !entry.IsDir() {
			continue
		}
		path := filepath.Join(s.root, entry.Name())
		exists, err := fileExists(filepath.Join(path, "model_logs.db"))
		if err != nil {
			return nil, err
		}
		if exists {
			name := names[entry.Name()]
			if name == "" {
				name = entry.Name()
			}
			sessions = append(sessions, Session{ID: entry.Name(), Name: name, Path: path})
		}
	}
	return sessions, nil
}

func (s *Store) sessionNames(ctx context.Context) (map[string]string, error) {
	names := make(map[string]string)
	path := filepath.Join(s.root, "sessions.db")
	exists, err := fileExists(path)
	if err != nil || !exists {
		return names, err
	}
	db, err := openReadOnly(s.root, path)
	if err != nil {
		return nil, err
	}
	defer db.Close()
	rows, err := db.QueryContext(ctx, "SELECT name, path FROM sessions ORDER BY id")
	if err != nil {
		return nil, fmt.Errorf("read session names: %w", err)
	}
	defer rows.Close()
	for rows.Next() {
		var name, path string
		if err := rows.Scan(&name, &path); err != nil {
			return nil, fmt.Errorf("read session name: %w", err)
		}
		names[filepath.Base(filepath.Clean(path))] = name
	}
	return names, rows.Err()
}

func (s *Store) findSession(ctx context.Context, id string) (Session, error) {
	sessions, err := s.Sessions(ctx)
	if err != nil {
		return Session{}, err
	}
	for _, session := range sessions {
		if session.ID == id {
			return session, nil
		}
	}
	return Session{}, fmt.Errorf("%w: session %q", ErrNotFound, id)
}

func (s *Store) Overview(ctx context.Context, id string) (*Overview, error) {
	session, err := s.findSession(ctx, id)
	if err != nil {
		return nil, err
	}
	stamp, err := sessionStamp(session)
	if err != nil {
		return nil, err
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	if cached, ok := s.cache[session.Path]; ok && cached.stamp == stamp {
		return cached.data, nil
	}
	data, err := readOverview(ctx, session)
	if err != nil {
		return nil, err
	}
	s.cache[session.Path] = cachedOverview{stamp: stamp, data: data}
	return data, nil
}

func sessionStamp(session Session) (string, error) {
	var stamp strings.Builder
	stamp.WriteString(session.Name)
	for _, name := range []string{"model_logs.db", "context.db", "memory.db"} {
		for _, suffix := range []string{"", "-wal"} {
			info, err := os.Stat(filepath.Join(session.Path, name+suffix))
			if errors.Is(err, os.ErrNotExist) {
				stamp.WriteString("|missing")
				continue
			}
			if err != nil {
				return "", fmt.Errorf("stat %s: %w", name+suffix, err)
			}
			fmt.Fprintf(&stamp, "|%d:%d", info.Size(), info.ModTime().UnixNano())
		}
	}
	entries, err := os.ReadDir(filepath.Join(session.Path, "model"))
	if errors.Is(err, os.ErrNotExist) {
		return stamp.String(), nil
	}
	if err != nil {
		return "", fmt.Errorf("stat model log files: %w", err)
	}
	for _, entry := range entries {
		if !strings.HasPrefix(entry.Name(), "log_i_") && !strings.HasPrefix(entry.Name(), "log_o_") {
			continue
		}
		info, err := entry.Info()
		if err != nil {
			return "", fmt.Errorf("stat %s: %w", entry.Name(), err)
		}
		fmt.Fprintf(&stamp, "|%s:%d:%d", entry.Name(), info.Size(), info.ModTime().UnixNano())
	}
	return stamp.String(), nil
}

func readOverview(ctx context.Context, session Session) (*Overview, error) {
	records, inline, err := readLogRows(ctx, session, " ORDER BY id")
	if err != nil {
		return nil, err
	}
	overview := &Overview{
		Session: session, Rounds: []RoundSummary{}, Memories: []Memory{},
		Warnings: []string{}, UpdatedAt: time.Now().UTC().Format(time.RFC3339),
		searchText: make(map[int64]string, len(records)),
	}
	var previous *parsedRound
	counters := make(tokenCounter)
	for _, row := range records {
		if err := ctx.Err(); err != nil {
			return nil, err
		}
		current := parseRound(session, row, inline)
		if err := populateTokens(current, counters); err != nil {
			return nil, fmt.Errorf("round %d token accounting: %w", row.id, err)
		}
		overview.searchText[row.id] = roundSearchText(current)
		if previous != nil && previous.validRequest && current.validRequest {
			change, _, _ := compareRounds(previous, current)
			current.summary.Change = &change
		}
		overview.Rounds = append(overview.Rounds, current.summary)
		stats := &overview.Stats
		stats.Rounds++
		stats.ToolCalls += len(current.summary.ToolCalls)
		stats.PeakMessages = max(stats.PeakMessages, current.summary.MessageCount)
		stats.PeakChars = max(stats.PeakChars, current.summary.ContextChars)
		if current.summary.Error != "" {
			stats.ErroredRounds++
		}
		if change := current.summary.Change; change != nil && change.Removed > 0 {
			stats.Compactions++
			stats.RemovedMessages += change.Removed
		}
		if usage := current.summary.Usage; usage != nil {
			stats.ReportedUsageRounds++
			stats.InputTokens += usage.PromptTokens
			stats.OutputTokens += usage.CompletionTokens
		}
		previous = current
	}
	loadCompanionState(ctx, session, overview)
	return overview, nil
}

func (s *Store) Round(ctx context.Context, sessionID string, id int64) (*RoundDetail, error) {
	session, err := s.findSession(ctx, sessionID)
	if err != nil {
		return nil, err
	}
	records, inline, err := readLogRows(ctx, session,
		" WHERE id = ? OR id = (SELECT MAX(id) FROM model_logs WHERE id < ?) OR id = (SELECT MIN(id) FROM model_logs WHERE id > ?) ORDER BY id",
		id, id, id)
	if err != nil {
		return nil, err
	}
	var previous, current, next *parsedRound
	var currentRow logRow
	for _, row := range records {
		parsed := parseRound(session, row, inline)
		switch {
		case row.id < id:
			previous = parsed
		case row.id == id:
			current, currentRow = parsed, row
		case row.id > id:
			next = parsed
		}
	}
	if current == nil {
		return nil, fmt.Errorf("%w: round %d", ErrNotFound, id)
	}
	if err := populateTokens(current, make(tokenCounter)); err != nil {
		return nil, fmt.Errorf("round %d token accounting: %w", id, err)
	}
	detail := &RoundDetail{
		Round: current.summary, Request: current.request, Response: current.response,
		Messages: current.messages, Responses: current.responses,
		Choices: current.choices, Executions: toolExecutions(current, next),
		Source: LogSource{Storage: "sqlite-json", Database: filepath.Join(session.Path, "model_logs.db")},
	}
	if !inline {
		detail.Source.Storage = "indexed-files"
		detail.Source.RequestRef, detail.Source.ResponseRef = currentRow.request.String, currentRow.response.String
	}
	if previous != nil {
		detail.PreviousID = &previous.summary.ID
	}
	if next != nil {
		detail.NextID = &next.summary.ID
	}
	if previous != nil && previous.validRequest && current.validRequest {
		summary, removed, evidence := compareRounds(previous, current)
		detail.Round.Change = &summary
		detail.Change = &ChangeDetail{ChangeSummary: summary, RemovedMessages: removed, Compactions: evidence}
	}
	return detail, nil
}

type logRow struct {
	id           int64
	timestamp    string
	request      sql.NullString
	response     sql.NullString
	requestTime  sql.NullString
	responseTime sql.NullString
}

// Release SQLite read locks before doing file I/O and JSON/diff processing.
func readLogRows(ctx context.Context, session Session, clause string, args ...any) ([]logRow, bool, error) {
	db, inline, err := openModelDB(ctx, session)
	if err != nil {
		return nil, false, err
	}
	defer db.Close()
	rows, err := db.QueryContext(ctx, logSelect(inline)+clause, args...)
	if err != nil {
		return nil, false, fmt.Errorf("query model logs: %w", err)
	}
	defer rows.Close()
	records := make([]logRow, 0)
	for rows.Next() {
		row, err := scanLog(rows)
		if err != nil {
			return nil, false, err
		}
		records = append(records, row)
	}
	if err := rows.Err(); err != nil {
		return nil, false, fmt.Errorf("read model logs: %w", err)
	}
	return records, inline, nil
}

func scanLog(rows *sql.Rows) (logRow, error) {
	var row logRow
	if err := rows.Scan(&row.id, &row.timestamp, &row.request, &row.response, &row.requestTime, &row.responseTime); err != nil {
		return row, fmt.Errorf("scan model log: %w", err)
	}
	return row, nil
}

func openModelDB(ctx context.Context, session Session) (*sql.DB, bool, error) {
	db, err := openReadOnly(session.Path, filepath.Join(session.Path, "model_logs.db"))
	if err != nil {
		return nil, false, err
	}
	rows, err := db.QueryContext(ctx, "SELECT name FROM pragma_table_info('model_logs')")
	if err != nil {
		db.Close()
		return nil, false, fmt.Errorf("inspect model log schema: %w", err)
	}
	columns := make(map[string]bool)
	for rows.Next() {
		var name string
		if err := rows.Scan(&name); err != nil {
			rows.Close()
			db.Close()
			return nil, false, fmt.Errorf("inspect model log column: %w", err)
		}
		columns[name] = true
	}
	err = rows.Err()
	rows.Close()
	if err != nil {
		db.Close()
		return nil, false, fmt.Errorf("inspect model log schema: %w", err)
	}
	if columns["id"] && columns["timestamp"] && columns["request"] && columns["response"] &&
		columns["request_time"] && columns["response_time"] {
		return db, true, nil
	}
	if columns["id"] && columns["timestamp"] && columns["inputPath"] && columns["outputPath"] {
		return db, false, nil
	}
	db.Close()
	return nil, false, fmt.Errorf("unsupported model_logs schema in %s", session.Path)
}

func logSelect(inline bool) string {
	if inline {
		return "SELECT id, timestamp, request, response, request_time, response_time FROM model_logs"
	}
	return "SELECT id, timestamp, inputPath, outputPath, NULL, NULL FROM model_logs"
}

type parsedRound struct {
	summary      RoundSummary
	request      string
	response     string
	messages     []Message
	responses    []Message
	choices      []Choice
	validRequest bool
}

func parseRound(session Session, row logRow, inline bool) *parsedRound {
	result := &parsedRound{
		summary: RoundSummary{
			ID: row.id, Timestamp: logTime(row.timestamp),
			RequestTime: optionalLogTime(row.requestTime), ResponseTime: optionalLogTime(row.responseTime),
			ToolCalls: []string{}, CompactionTools: []string{},
		},
		messages: []Message{}, responses: []Message{}, choices: []Choice{},
	}
	var problems []string
	rt, err := readRT(row)
	if err != nil {
		problems = append(problems, "RT: "+err.Error())
	}
	result.summary.RTMillis = rt
	request, err := readPayload(session, row.request, inline)
	if err != nil {
		problems = append(problems, "request: "+err.Error())
	} else {
		result.request = request
		result.summary.RequestBytes = len(request)
		var data struct {
			Model    string            `json:"model"`
			Messages json.RawMessage   `json:"messages"`
			Tools    []json.RawMessage `json:"tools"`
		}
		if err := json.Unmarshal([]byte(request), &data); err != nil {
			problems = append(problems, "request JSON: "+err.Error())
		} else if len(data.Messages) == 0 || bytes.Equal(bytes.TrimSpace(data.Messages), []byte("null")) {
			problems = append(problems, "request.messages must be an array")
		} else if messages, err := parseMessages(data.Messages); err != nil {
			problems = append(problems, "request.messages: "+err.Error())
		} else {
			result.messages = messages
			result.validRequest = true
			result.summary.Model = data.Model
			result.summary.ToolCount = len(data.Tools)
			result.summary.MessageCount = len(messages)
			for _, message := range messages {
				result.summary.ContextChars += message.Characters
			}
		}
	}
	response, err := readPayload(session, row.response, inline)
	if err != nil {
		problems = append(problems, "response: "+err.Error())
	} else {
		result.response = response
		result.summary.ResponseBytes = len(response)
		if err := result.parseResponse(response); err != nil {
			problems = append(problems, "response: "+err.Error())
		}
	}
	result.summary.Error = strings.Join(problems, "\n")
	return result
}

func (p *parsedRound) parseResponse(response string) error {
	var data struct {
		Choices json.RawMessage `json:"choices"`
		Usage   json.RawMessage `json:"usage"`
	}
	if err := json.Unmarshal([]byte(response), &data); err != nil {
		return fmt.Errorf("invalid JSON: %w", err)
	}
	var problems []error
	usage, accounting, err := readTokenUsage(data.Usage)
	p.summary.Usage, p.summary.Tokens = usage, accounting
	if err != nil {
		problems = append(problems, err)
		accounting.Warnings = append(accounting.Warnings, err.Error()+"；不采用无效 usage，分别使用可用的文本估算。")
	}
	var choices []json.RawMessage
	if len(data.Choices) == 0 || bytes.Equal(bytes.TrimSpace(data.Choices), []byte("null")) {
		return errors.Join(append(problems, errors.New("choices must be an array"))...)
	}
	if err := json.Unmarshal(data.Choices, &choices); err != nil {
		return errors.Join(append(problems, fmt.Errorf("choices: %w", err))...)
	}
	p.summary.ChoiceCount = len(choices)
	for position, raw := range choices {
		choice := Choice{Position: position, Raw: raw}
		var fields struct {
			Index        *int            `json:"index"`
			Message      json.RawMessage `json:"message"`
			FinishReason string          `json:"finish_reason"`
		}
		if err := json.Unmarshal(raw, &fields); err != nil {
			choice.Error = err.Error()
		} else {
			choice.Index, choice.FinishReason = fields.Index, fields.FinishReason
			message, err := parseMessage(fields.Message, position+1)
			if err != nil {
				choice.Error = err.Error()
			} else {
				choice.Message = &message
			}
		}
		p.choices = append(p.choices, choice)
		if choice.Error != "" {
			problems = append(problems, fmt.Errorf("choice position %d: %s", position, choice.Error))
			continue
		}
		message := *choice.Message
		p.responses = append(p.responses, message)
		for _, call := range message.ToolCalls {
			p.summary.ToolCalls = append(p.summary.ToolCalls, call.Name)
			if position == 0 && isContextMaintenance(call.Name) {
				p.summary.CompactionRequested = true
				p.summary.CompactionTools = append(p.summary.CompactionTools, call.Name)
			}
		}
		if position == 0 {
			p.summary.FinishReason = choice.FinishReason
			p.summary.Preview = truncate(strings.TrimSpace(message.Content), 150)
			if p.summary.Preview == "" {
				names := make([]string, 0, len(message.ToolCalls))
				for _, call := range message.ToolCalls {
					names = append(names, call.Name)
				}
				p.summary.Preview = strings.Join(names, " · ")
			}
		}
	}
	return errors.Join(problems...)
}

func toolExecutions(current, next *parsedRound) []ToolExecution {
	added := []int{}
	if next != nil && next.validRequest && current.validRequest {
		added = diffMessages(current.messages, next.messages).added
	}
	return toolExecutionsWithAdded(current, next, added)
}

func toolExecutionsWithAdded(current, next *parsedRound, added []int) []ToolExecution {
	executions := []ToolExecution{}
	ids := make(map[string]int)
	if len(current.choices) > 0 && current.choices[0].Message != nil {
		for _, call := range current.choices[0].Message.ToolCalls {
			ids[call.ID]++
		}
	}
	for _, choice := range current.choices {
		if choice.Message == nil {
			continue
		}
		for _, call := range choice.Message.ToolCalls {
			execution := ToolExecution{Call: call, ChoicePosition: choice.Position, Status: "unobserved", Results: []Message{}}
			switch {
			case choice.Position != 0:
				execution.Status = "alternative"
				execution.Note = "Agent 仅执行响应数组的第一个 choice，不推断备选 choice 的工具已执行。"
			case call.ID == "":
				execution.Note = "调用 ID 缺失，无法可靠关联工具返回。"
			case ids[call.ID] > 1:
				execution.Status = "ambiguous"
				execution.Note = "首个 choice 中出现重复调用 ID，无法唯一关联返回。"
			case next == nil:
				execution.Status = "pending"
				execution.Note = "尚无后继请求，无法观察工具返回。"
			case !current.validRequest || !next.validRequest:
				execution.Note = "当前或后继请求无法解析，不能确认返回是否为新增消息。"
			default:
				for _, index := range added {
					message := next.messages[index]
					if message.Role == "tool" && message.ToolCallID == call.ID {
						execution.Results = append(execution.Results, message)
					}
				}
				if len(execution.Results) > 0 {
					execution.ResultRoundID = &next.summary.ID
					execution.Status = "returned"
					if len(execution.Results) > 1 {
						execution.Status = "ambiguous"
						execution.Note = "后继请求出现多个相同调用 ID 的新增返回，保留全部结果。"
					} else if !matchesCompactionResult(call, execution.Results[0]) {
						if isMaintenanceRejection(call, execution.Results[0]) {
							execution.Status = "error"
							execution.Note = "整批维护校验被拒绝，工作记录维护与上下文裁剪均未执行。"
						} else if strings.HasPrefix(strings.TrimSpace(execution.Results[0].Content), "error:") {
							execution.Status = "error"
						}
					}
				}
			}
			executions = append(executions, execution)
		}
	}
	return executions
}

func parseMessages(raw json.RawMessage) ([]Message, error) {
	var items []json.RawMessage
	if err := json.Unmarshal(raw, &items); err != nil {
		return nil, err
	}
	messages := make([]Message, 0, len(items))
	for index, item := range items {
		message, err := parseMessage(item, index+1)
		if err != nil {
			return nil, fmt.Errorf("message %d: %w", index+1, err)
		}
		messages = append(messages, message)
	}
	return messages, nil
}

func parseMessage(raw json.RawMessage, index int) (Message, error) {
	var data struct {
		Role       string          `json:"role"`
		Content    json.RawMessage `json:"content"`
		ToolCallID string          `json:"tool_call_id"`
		ToolCalls  []struct {
			ID       string `json:"id"`
			Type     string `json:"type"`
			Function struct {
				Name      string `json:"name"`
				Arguments string `json:"arguments"`
			} `json:"function"`
			Custom struct {
				Name  string `json:"name"`
				Input string `json:"input"`
			} `json:"custom"`
		} `json:"tool_calls"`
	}
	if err := json.Unmarshal(raw, &data); err != nil {
		return Message{}, err
	}
	if data.Role == "" {
		return Message{}, errors.New("missing role")
	}
	var value any
	decoder := json.NewDecoder(bytes.NewReader(raw))
	decoder.UseNumber()
	if err := decoder.Decode(&value); err != nil {
		return Message{}, err
	}
	canonical, err := json.Marshal(value)
	if err != nil {
		return Message{}, err
	}
	message := Message{
		Index: index, Role: data.Role, Content: contentText(data.Content),
		ToolCallID: data.ToolCallID, ToolCalls: []ToolCall{}, Raw: raw,
		Characters: utf8.RuneCount(canonical), key: sha256.Sum256(canonical),
	}
	for _, call := range data.ToolCalls {
		item := ToolCall{ID: call.ID, Name: call.Function.Name, Arguments: call.Function.Arguments}
		if call.Type == "custom" {
			item.Name, item.Arguments = call.Custom.Name, call.Custom.Input
		}
		message.ToolCalls = append(message.ToolCalls, item)
	}
	return message, nil
}

func contentText(raw json.RawMessage) string {
	if len(raw) == 0 || bytes.Equal(bytes.TrimSpace(raw), []byte("null")) {
		return ""
	}
	var text string
	if json.Unmarshal(raw, &text) == nil {
		return text
	}
	var blocks []json.RawMessage
	if json.Unmarshal(raw, &blocks) == nil {
		texts := make([]string, 0, len(blocks))
		for _, block := range blocks {
			var part struct {
				Type string `json:"type"`
				Text string `json:"text"`
			}
			if json.Unmarshal(block, &part) == nil && (part.Type == "text" || part.Type == "input_text") {
				texts = append(texts, part.Text)
			} else {
				texts = append(texts, string(block))
			}
		}
		return strings.Join(texts, "\n")
	}
	return string(raw)
}

func readPayload(session Session, value sql.NullString, inline bool) (string, error) {
	if !value.Valid {
		return "", errors.New("NULL log payload")
	}
	if inline {
		return value.String, nil
	}
	if strings.TrimSpace(value.String) == "" {
		return "", errors.New("empty log file path")
	}
	// Old indexes can contain absolute paths from before a session was moved.
	path := filepath.Join(session.Path, "model", filepath.Base(value.String))
	resolved, err := scopedPath(session.Path, path)
	if err != nil {
		return "", err
	}
	data, err := os.ReadFile(resolved)
	if err != nil {
		return "", fmt.Errorf("read %s: %w", filepath.Base(path), err)
	}
	return string(data), nil
}

func optionalLogTime(value sql.NullString) *string {
	if !value.Valid {
		return nil
	}
	normalized := logTime(value.String)
	return &normalized
}

func logTime(value string) string {
	parsed, err := parseLogTime(value)
	if err != nil {
		return value
	}
	return parsed.UTC().Format(time.RFC3339Nano)
}

func parseLogTime(value string) (time.Time, error) {
	for _, layout := range []string{
		time.RFC3339Nano,
		"2006-01-02 15:04:05.999999999-07:00",
		"2006-01-02 15:04:05.999999999",
	} {
		if parsed, err := time.Parse(layout, value); err == nil {
			return parsed, nil
		}
	}
	return time.Time{}, fmt.Errorf("invalid timestamp %q", value)
}

func readRT(row logRow) (*float64, error) {
	if !row.requestTime.Valid && !row.responseTime.Valid {
		return nil, nil
	}
	if !row.requestTime.Valid || !row.responseTime.Valid {
		return nil, errors.New("request_time and response_time must both be recorded")
	}
	start, err := parseLogTime(row.requestTime.String)
	if err != nil {
		return nil, fmt.Errorf("request_time: %w", err)
	}
	end, err := parseLogTime(row.responseTime.String)
	if err != nil {
		return nil, fmt.Errorf("response_time: %w", err)
	}
	if end.Before(start) {
		return nil, errors.New("response_time precedes request_time")
	}
	millis := float64(end.Sub(start)) / float64(time.Millisecond)
	return &millis, nil
}

func truncate(value string, length int) string {
	runes := []rune(value)
	if len(runes) <= length {
		return value
	}
	return string(runes[:length]) + "…"
}

func fileExists(path string) (bool, error) {
	info, err := os.Stat(path)
	if errors.Is(err, os.ErrNotExist) {
		return false, nil
	}
	if err != nil {
		return false, fmt.Errorf("stat %s: %w", path, err)
	}
	return !info.IsDir(), nil
}

func scopedPath(root, path string) (string, error) {
	resolved, err := filepath.EvalSymlinks(path)
	if err != nil {
		return "", fmt.Errorf("resolve %s: %w", path, err)
	}
	relative, err := filepath.Rel(root, resolved)
	if err != nil || relative == ".." || strings.HasPrefix(relative, ".."+string(filepath.Separator)) {
		return "", fmt.Errorf("path escapes log root: %s", path)
	}
	return resolved, nil
}

func openReadOnly(root, path string) (*sql.DB, error) {
	resolved, err := scopedPath(root, path)
	if err != nil {
		return nil, err
	}
	dsn := url.URL{Scheme: "file", Path: filepath.ToSlash(resolved)}
	query := url.Values{"mode": {"ro"}, "_pragma": {"busy_timeout(5000)"}}
	dsn.RawQuery = query.Encode()
	db, err := sql.Open("sqlite", dsn.String())
	if err != nil {
		return nil, fmt.Errorf("open %s read-only: %w", path, err)
	}
	db.SetMaxOpenConns(1)
	return db, nil
}

func loadCompanionState(ctx context.Context, session Session, overview *Overview) {
	history, err := readHistory(ctx, session)
	if err != nil {
		overview.Warnings = append(overview.Warnings, "context.db: "+err.Error())
	} else {
		overview.History = history
		if !history.Available {
			overview.Warnings = append(overview.Warnings, "未找到 context.db，裁剪仅根据相邻模型请求计算。")
		}
	}
	memories, available, err := readMemories(ctx, session)
	if err != nil {
		overview.Warnings = append(overview.Warnings, "memory.db: "+err.Error())
	} else if !available {
		overview.Warnings = append(overview.Warnings, "未找到 memory.db，无法展示持久工作记忆。")
	} else {
		overview.Memories = memories
	}
}

func readHistory(ctx context.Context, session Session) (HistoryState, error) {
	state := HistoryState{Roles: []RoleCount{}}
	path := filepath.Join(session.Path, "context.db")
	exists, err := fileExists(path)
	if err != nil || !exists {
		return state, err
	}
	db, err := openReadOnly(session.Path, path)
	if err != nil {
		return state, err
	}
	defer db.Close()
	rows, err := db.QueryContext(ctx, "SELECT role, SUM(CASE WHEN removed = 0 THEN 1 ELSE 0 END), SUM(CASE WHEN removed != 0 THEN 1 ELSE 0 END) FROM history GROUP BY role ORDER BY role")
	if err != nil {
		return state, err
	}
	defer rows.Close()
	for rows.Next() {
		var count RoleCount
		if err := rows.Scan(&count.Role, &count.Active, &count.Removed); err != nil {
			return state, err
		}
		state.Roles = append(state.Roles, count)
		state.Active += count.Active
		state.Removed += count.Removed
	}
	if err := rows.Err(); err != nil {
		return state, err
	}
	state.Available = true
	return state, nil
}

func readMemories(ctx context.Context, session Session) ([]Memory, bool, error) {
	memories := []Memory{}
	path := filepath.Join(session.Path, "memory.db")
	exists, err := fileExists(path)
	if err != nil || !exists {
		return memories, false, err
	}
	db, err := openReadOnly(session.Path, path)
	if err != nil {
		return nil, true, err
	}
	defer db.Close()
	rows, err := db.QueryContext(ctx, "SELECT id, content, updated_at, removed, messages FROM memory ORDER BY id")
	if err != nil {
		return nil, true, err
	}
	defer rows.Close()
	for rows.Next() {
		var item Memory
		var messages sql.NullString
		if err := rows.Scan(&item.ID, &item.Content, &item.UpdatedAt, &item.Removed, &messages); err != nil {
			return nil, true, err
		}
		if messages.Valid {
			item.Messages = &messages.String
		}
		memories = append(memories, item)
	}
	return memories, true, rows.Err()
}
