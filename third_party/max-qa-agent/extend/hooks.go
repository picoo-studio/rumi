package extend

import (
	"context"
	"errors"
	"os"
	"path/filepath"
)

type FileOperation string

const (
	FileRead   FileOperation = "read"
	FileDelete FileOperation = "delete"
	FileModify FileOperation = "modify"
	FileMove   FileOperation = "move"
	FileCreate FileOperation = "create"
)

// FileEvent describes an observed operation, not a request or a rollback promise.
// Paths are absolute, with root aliases normalized but file symlinks unresolved.
type FileEvent struct {
	Operation    FileOperation
	Action       string
	CallID       string
	Path         string
	TargetPath   string
	IsDir        bool
	ReadOnly     bool
	ContentHash  string
	BeforeHash   string
	AfterHash    string
	CallEffect   string
	ErrorCode    string
	ErrorMessage string
}

// FileHooks run synchronously after filesystem resources and locks are released.
// Callbacks may reenter the tool; concurrent calls may invoke them concurrently.
// Callbacks must not panic. Their execution is not subject to the tool timeout.
type FileHooks struct {
	OnRead   func(FileEvent)
	OnDelete func(FileEvent)
	OnModify func(FileEvent)
	OnMove   func(FileEvent)
	OnCreate func(FileEvent)
}

// SetHooks replaces this instance's hooks. Each call snapshots its hooks on entry.
// Passing FileHooks{} disables hooks for subsequent calls.
func (t *FileTool) SetHooks(hooks FileHooks) {
	t.hooksMu.Lock()
	t.hooks = hooks
	t.hooksMu.Unlock()
}

func (h FileHooks) callback(operation FileOperation) func(FileEvent) {
	switch operation {
	case FileRead:
		return h.OnRead
	case FileDelete:
		return h.OnDelete
	case FileModify:
		return h.OnModify
	case FileMove:
		return h.OnMove
	case FileCreate:
		return h.OnCreate
	}
	return nil
}

type fileEventsKey struct{}

type fileEvents struct {
	hooks   FileHooks
	workdir string
	action  string
	callID  string
	events  []FileEvent
}

func (t *FileTool) newFileEvents(action, callID string) *fileEvents {
	t.hooksMu.RLock()
	hooks := t.hooks
	t.hooksMu.RUnlock()
	if hooks.OnRead == nil && hooks.OnDelete == nil && hooks.OnModify == nil &&
		hooks.OnMove == nil && hooks.OnCreate == nil {
		return nil
	}
	return &fileEvents{hooks: hooks, workdir: t.workdir, action: action, callID: callID}
}

func observeFile(ctx context.Context, root *os.Root, event FileEvent) {
	events, _ := ctx.Value(fileEventsKey{}).(*fileEvents)
	if events == nil || events.hooks.callback(event.Operation) == nil {
		return
	}
	event.Action, event.CallID = events.action, events.callID
	event.Path = filepath.Join(root.Name(), event.Path)
	if event.TargetPath != "" {
		event.TargetPath = filepath.Join(root.Name(), event.TargetPath)
	}
	event.ReadOnly = root.Name() != events.workdir
	events.events = append(events.events, event)
}

func observeCommit(ctx context.Context, root *os.Root, name, beforeHash, afterHash string, receipt commitReceipt) {
	if !receipt.Committed {
		return
	}
	operation := FileCreate
	if beforeHash != "" {
		operation = FileModify
	}
	observeFile(ctx, root, FileEvent{
		Operation: operation, Path: name, BeforeHash: beforeHash, AfterHash: afterHash,
	})
}

func (events *fileEvents) dispatch(err error, mutation bool) {
	if events == nil {
		return
	}
	effect, code, message := "none", "", ""
	if mutation && err == nil {
		effect = "applied"
	}
	if err != nil {
		var failed *ToolError
		if errors.As(err, &failed) {
			effect, code, message = failed.Effect, failed.Code, failed.Message
		} else {
			effect, code, message = "unknown", "UNKNOWN_ERROR", err.Error()
		}
	}
	for _, event := range events.events {
		event.CallEffect, event.ErrorCode, event.ErrorMessage = effect, code, message
		events.hooks.callback(event.Operation)(event)
	}
}
