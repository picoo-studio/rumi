package extend

import (
	"agent/core"
	"bytes"
	"context"
	"crypto/rand"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"sync"
	"time"
	"unicode/utf8"
)

const (
	maxArguments      = 64 * 1024
	maxWriteArguments = 2 * 1024 * 1024
	maxFileBytes      = 20 * 1024 * 1024
	maxPageBytes      = 50 * 1024
	maxEntries        = 100_000
	maxSearchBytes    = 128 * 1024 * 1024
	maxLineBytes      = 1024 * 1024
	maxPatternBytes   = 8 * 1024
	maxCursors        = 128
	maxCalls          = 256
	cursorLifetime    = 10 * time.Minute
)

var modificationGate = make(chan struct{}, 1)

var _ core.Tool = (*FileTool)(nil)

// FileTool exposes one writable workdir and optional read-only directory roots.
type FileTool struct {
	fileRoot
	readOnly  []fileRoot
	lifecycle sync.RWMutex
	closed    bool
	hooksMu   sync.RWMutex
	hooks     FileHooks
	mu        sync.Mutex
	cursors   map[string]readCursor
	calls     map[string]*callRecord
}

type callRecord struct {
	signature [32]byte
	done      chan struct{}
	output    string
	err       error
	finished  time.Time
}

// ToolError preserves partial effects even when core discards the result string.
type ToolError struct {
	Code    string `json:"code"`
	Message string `json:"message"`
	Effect  string `json:"effect"`
	Data    any    `json:"data,omitempty"`
	cause   error
}

func (e *ToolError) Error() string {
	data, err := encodeJSON(e)
	if err != nil {
		return fmt.Sprintf("%s: %s; encoding error details: %v", e.Code, e.Message, err)
	}
	return string(data)
}

func (e *ToolError) Unwrap() error { return e.cause }

func failure(code, message string) *ToolError {
	return &ToolError{Code: code, Message: message, Effect: "none"}
}

func contextError(ctx context.Context) *ToolError {
	if errors.Is(ctx.Err(), context.DeadlineExceeded) {
		return &ToolError{Code: "TIMEOUT", Message: "Tool deadline exceeded.", Effect: "none", cause: ctx.Err()}
	}
	return &ToolError{Code: "CANCELLED", Message: "Tool call cancelled.", Effect: "none", cause: ctx.Err()}
}

func fileError(operation, name string, err error) *ToolError {
	code := "STORAGE_ERROR"
	if errors.Is(err, os.ErrNotExist) {
		code = "FILE_NOT_FOUND"
	} else if errors.Is(err, os.ErrExist) {
		code = "FILE_EXISTS"
	} else if errors.Is(err, os.ErrPermission) {
		code = "ACCESS_DENIED"
	}
	return &ToolError{
		Code: code, Message: fmt.Sprintf("%s %q: %v", operation, filepath.ToSlash(name), err),
		Effect: "none", cause: err,
	}
}

func encodeJSON(value any) ([]byte, error) {
	var out bytes.Buffer
	encoder := json.NewEncoder(&out)
	encoder.SetEscapeHTML(false)
	if err := encoder.Encode(value); err != nil {
		return nil, err
	}
	return bytes.TrimSuffix(out.Bytes(), []byte("\n")), nil
}

// NewFileTool grants writes only to workdir. Extra roots are read-only and
// require absolute paths in tool requests. All roots must already exist.
func NewFileTool(workdir string, readOnlyDirs ...string) (*FileTool, error) {
	if runtime.GOOS == "js" || runtime.GOOS == "plan9" {
		return nil, failure("UNSUPPORTED_PLATFORM", "This platform cannot enforce the required os.Root boundary.")
	}
	writable, err := newFileRoot(workdir)
	if err != nil {
		return nil, err
	}
	tool := &FileTool{
		fileRoot: writable,
		cursors:  make(map[string]readCursor), calls: make(map[string]*callRecord),
	}
	for _, directory := range readOnlyDirs {
		readOnly, err := newFileRoot(directory)
		if err != nil {
			return nil, fmt.Errorf("initialize read-only directory %q: %w", directory, err)
		}
		if _, inside := writable.contains(readOnly.workdir); inside || os.SameFile(writable.rootInfo, readOnly.rootInfo) {
			return nil, failure("INVALID_ARGUMENTS", "A read-only root must not equal or be inside workdir.")
		}
		tool.readOnly = append(tool.readOnly, readOnly)
	}
	return tool, nil
}

func (t *FileTool) NameSpace() string { return "file" }

func (t *FileTool) WorkDir() string { return t.workdir }

func (r fileRoot) relative(name string) (string, *ToolError) {
	if name == "" || !utf8.ValidString(name) || strings.ContainsRune(name, 0) || len(name) > 4096 {
		return "", failure("INVALID_ARGUMENTS", "Path must be a non-empty UTF-8 string of at most 4096 bytes without NUL.")
	}
	clean := filepath.Clean(name)
	if filepath.IsAbs(clean) {
		absolute := clean
		var err error
		clean, err = filepath.Rel(r.workdir, clean)
		if err != nil {
			return "", failure("PATH_OUTSIDE_WORKDIR", "Path is outside workdir.")
		}
		if !filepath.IsLocal(clean) && r.inputDir != r.workdir {
			clean, err = filepath.Rel(r.inputDir, absolute)
			if err != nil {
				return "", failure("PATH_OUTSIDE_WORKDIR", "Path is outside workdir.")
			}
		}
	}
	if !filepath.IsLocal(clean) {
		return "", failure("PATH_OUTSIDE_WORKDIR", "Path is outside workdir.")
	}
	return clean, nil
}

func (t *FileTool) relative(name string) (string, *ToolError) {
	relative, failed := t.fileRoot.relative(name)
	if failed != nil && failed.Code == "PATH_OUTSIDE_WORKDIR" && filepath.IsAbs(name) {
		if _, _, allowed := t.readOnlyRoot(name); allowed {
			return "", failure("READ_ONLY_PATH", "This path is in a read-only root; mutation targets must be inside workdir.")
		}
	}
	return relative, failed
}

func decodeArguments(arguments string, target any, allowed, required []string, maximum int) *ToolError {
	if len(arguments) > maximum {
		return failure("RESOURCE_LIMIT", fmt.Sprintf("Arguments exceed %d UTF-8 bytes.", maximum))
	}
	if !utf8.ValidString(arguments) {
		return failure("INVALID_ARGUMENTS", "Arguments must be valid UTF-8 JSON.")
	}
	decoder := json.NewDecoder(strings.NewReader(arguments))
	first, err := decoder.Token()
	if err != nil || first != json.Delim('{') {
		return failure("INVALID_ARGUMENTS", "Arguments must be one JSON object.")
	}
	fields := make(map[string]json.RawMessage)
	for decoder.More() {
		token, err := decoder.Token()
		if err != nil {
			return failure("INVALID_ARGUMENTS", "Invalid JSON object.")
		}
		name, ok := token.(string)
		if !ok {
			return failure("INVALID_ARGUMENTS", "Invalid JSON field name.")
		}
		known := false
		for _, candidate := range allowed {
			known = known || name == candidate
		}
		if !known {
			return failure("INVALID_ARGUMENTS", "Unknown argument: "+name)
		}
		if _, exists := fields[name]; exists {
			return failure("INVALID_ARGUMENTS", "Duplicate argument: "+name)
		}
		var value json.RawMessage
		if err := decoder.Decode(&value); err != nil {
			return failure("INVALID_ARGUMENTS", "Invalid JSON value for "+name)
		}
		if bytes.Equal(bytes.TrimSpace(value), []byte("null")) {
			return failure("INVALID_ARGUMENTS", "Argument cannot be null: "+name)
		}
		fields[name] = value
	}
	if _, err := decoder.Token(); err != nil {
		return failure("INVALID_ARGUMENTS", "Unterminated JSON object.")
	}
	if _, err := decoder.Token(); !errors.Is(err, io.EOF) {
		return failure("INVALID_ARGUMENTS", "Arguments must contain exactly one JSON object.")
	}
	for _, name := range required {
		if _, exists := fields[name]; !exists {
			return failure("INVALID_ARGUMENTS", "Missing argument: "+name)
		}
	}
	if err := json.Unmarshal([]byte(arguments), target); err != nil {
		return failure("INVALID_ARGUMENTS", "Invalid argument type: "+err.Error())
	}
	return nil
}

func (t *FileTool) Execute(action, callID, arguments string, timeout time.Duration) (output string, resultErr error) {
	return t.ExecuteContext(context.Background(), action, callID, arguments, timeout)
}

func (t *FileTool) ExecuteContext(parent context.Context, action, callID, arguments string, timeout time.Duration) (output string, resultErr error) {
	mutation := action == "edit" || action == "write" || action == "apply_patch" ||
		action == "mkdir" || action == "remove" || action == "copy"
	t.lifecycle.RLock()
	events := t.newFileEvents(action, callID)
	defer func() {
		t.lifecycle.RUnlock()
		events.dispatch(resultErr, mutation)
	}()
	if t.closed {
		err := failure("TOOL_CLOSED", "File tool has been closed.")
		return err.Error(), err
	}
	switch action {
	case "read", "glob", "grep", "edit", "write", "apply_patch", "stat", "mkdir", "remove", "copy":
	default:
		err := failure("UNKNOWN_ACTION", "Unknown file action: "+action)
		return err.Error(), err
	}
	if timeout <= 0 {
		err := failure("INVALID_ARGUMENTS", "timeout must be positive.")
		return err.Error(), err
	}
	cap := 30 * time.Second
	if action == "glob" {
		cap = 10 * time.Second
	} else if action == "grep" {
		cap = 15 * time.Second
	}
	ctx, cancel := context.WithTimeout(parent, min(timeout, cap))
	defer cancel()
	if events != nil {
		ctx = context.WithValue(ctx, fileEventsKey{}, events)
	}

	var record *callRecord
	if mutation && callID != "" {
		var cached bool
		var err *ToolError
		record, cached, err = t.beginCall(ctx, callID, action, arguments)
		if err != nil {
			return err.Error(), err
		}
		if cached {
			return record.output, record.err
		}
	}
	output, err := t.execute(ctx, action, arguments, mutation)
	if record != nil {
		t.mu.Lock()
		record.output, record.err, record.finished = output, err, time.Now()
		close(record.done)
		t.mu.Unlock()
	}
	return output, err
}

func (t *FileTool) beginCall(ctx context.Context, callID, action, arguments string) (*callRecord, bool, *ToolError) {
	if len(callID) > 1024 || len(arguments) > maxWriteArguments {
		return nil, false, failure("RESOURCE_LIMIT", "Call ID or arguments exceed the input budget.")
	}
	signature := sha256.Sum256([]byte(action + "\x00" + arguments))
	t.mu.Lock()
	if previous := t.calls[callID]; previous != nil {
		t.mu.Unlock()
		if previous.signature != signature {
			return nil, false, failure("TOOL_CALL_CONFLICT", "Call ID was already used with different arguments.")
		}
		select {
		case <-ctx.Done():
			return nil, false, contextError(ctx)
		case <-previous.done:
			return previous, true, nil
		}
	}
	if len(t.calls) >= maxCalls {
		oldestID := ""
		var oldest time.Time
		for id, entry := range t.calls {
			if !entry.finished.IsZero() && (oldestID == "" || entry.finished.Before(oldest)) {
				oldestID, oldest = id, entry.finished
			}
		}
		if oldestID == "" {
			t.mu.Unlock()
			return nil, false, failure("RESOURCE_LIMIT", "Too many active file mutations.")
		}
		delete(t.calls, oldestID)
	}
	record := &callRecord{signature: signature, done: make(chan struct{})}
	t.calls[callID] = record
	t.mu.Unlock()
	return record, false, nil
}

func (t *FileTool) Close() {
	t.lifecycle.Lock()
	defer t.lifecycle.Unlock()
	t.closed = true
	t.mu.Lock()
	defer t.mu.Unlock()
	clear(t.cursors)
	clear(t.calls)
}

func (t *FileTool) execute(ctx context.Context, action, arguments string, mutation bool) (output string, resultErr error) {
	if mutation {
		select {
		case <-ctx.Done():
			err := contextError(ctx)
			return err.Error(), err
		case modificationGate <- struct{}{}:
		}
		defer func() { <-modificationGate }()
	}
	root, err := os.OpenRoot(t.workdir)
	if err != nil {
		failed := fileError("open workdir", ".", err)
		return failed.Error(), failed
	}
	defer func() {
		if err := root.Close(); err != nil {
			failed := fileError("close workdir", ".", err)
			if mutation {
				failed.Effect = "unknown"
			}
			if resultErr != nil {
				failed.Data = map[string]any{"previousError": resultErr.Error(), "result": output}
			} else {
				failed.Data = map[string]any{"result": output}
			}
			output, resultErr = failed.Error(), failed
		}
	}()
	info, err := root.Stat(".")
	if err != nil {
		failed := fileError("inspect workdir", ".", err)
		return failed.Error(), failed
	}
	if !os.SameFile(info, t.rootInfo) {
		failed := failure("WORKDIR_CHANGED", "workdir was replaced; construct a new FileTool explicitly.")
		return failed.Error(), failed
	}
	var value any
	var failed *ToolError
	switch action {
	case "read":
		value, failed = t.read(ctx, root, arguments)
	case "glob":
		value, failed = t.glob(ctx, root, arguments)
	case "grep":
		value, failed = t.grep(ctx, root, arguments)
	case "edit":
		value, failed = t.edit(ctx, root, arguments)
	case "write":
		value, failed = t.write(ctx, root, arguments)
	case "apply_patch":
		value, failed = t.applyPatch(ctx, root, arguments)
	case "stat":
		value, failed = t.stat(ctx, root, arguments)
	case "mkdir":
		value, failed = t.mkdir(ctx, root, arguments)
	case "remove":
		value, failed = t.remove(ctx, root, arguments)
	case "copy":
		value, failed = t.copy(ctx, root, arguments)
	}
	if failed != nil {
		return failed.Error(), failed
	}
	encoded, err := encodeJSON(value)
	if err != nil {
		failed := failure("RESULT_ENCODING_ERROR", err.Error())
		if mutation {
			failed.Effect = "applied"
		}
		return failed.Error(), failed
	}
	return string(encoded), nil
}

func digest(data []byte) string {
	sum := sha256.Sum256(data)
	return hex.EncodeToString(sum[:])
}

func randomID() (string, error) {
	var data [18]byte
	if _, err := rand.Read(data[:]); err != nil {
		return "", err
	}
	return hex.EncodeToString(data[:]), nil
}
