package core

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strings"
	"time"

	"github.com/modelcontextprotocol/go-sdk/mcp"
)

type LocalMCPTool struct {
	name           string
	command        string
	args           []string
	server         *mcp.ClientSession
	staleSnapshots map[string]bool
}

type MCPToolError struct {
	Code    string
	Message string
}

func (e *MCPToolError) Error() string {
	return fmt.Sprintf("MCP %s: %s", e.Code, e.Message)
}

func mcpResultError(content string) error {
	var envelope struct {
		Error struct {
			Code    string `json:"code"`
			Message string `json:"message"`
		} `json:"error"`
	}
	if json.Unmarshal([]byte(content), &envelope) == nil && envelope.Error.Code != "" {
		if envelope.Error.Code == "STALE_SNAPSHOT" {
			envelope.Error.Message += "；此快照不可再用于操作。必须 observe_ui 后在新快照重新确认目标，不得复用旧 node_id/ref，也不得自动重放点击。"
		}
		return &MCPToolError{Code: envelope.Error.Code, Message: envelope.Error.Message}
	}
	return fmt.Errorf("MCP 工具执行失败：%s", content)
}

type ToolAnnotation struct {
	DestructiveHint *bool  `json:"destructiveHint,omitempty"`
	IdempotentHint  bool   `json:"idempotentHint"`
	OpenWorldHint   *bool  `json:"openWorldHint,omitempty"`
	ReadOnlyHint    bool   `json:"readOnlyHint"`
	Title           string `json:"title,omitempty"`
}

func (m *LocalMCPTool) connect() error {

	clientInfo := mcp.Implementation{Name: "agent", Version: "v0.0.1"}

	client := mcp.NewClient(&clientInfo, nil)

	transport := &mcp.CommandTransport{Command: exec.Command(m.command, m.args...)}
	ctx, cancel := context.WithTimeout(context.Background(), time.Minute*5)
	defer cancel()
	server, err := client.Connect(ctx, transport, nil)
	if err != nil {
		return err
	}
	m.server = server
	return nil
}

func (m *LocalMCPTool) Close() {
	if m.server != nil {
		m.server.Close()
	}
}

func (m *LocalMCPTool) NameSpace() string {
	return m.name
}

func (m *LocalMCPTool) Execute(action, callId, arguments string, timeout time.Duration) (string, error) {
	return m.ExecuteContext(context.Background(), action, callId, arguments, timeout)
}

func (m *LocalMCPTool) ExecuteContext(parent context.Context, action, callId, arguments string, timeout time.Duration) (string, error) {
	ctx, cancel := context.WithTimeout(parent, timeout)
	defer cancel()
	var previous []string
	for attempt := 0; ; attempt++ {
		result, err := m.executeOnce(ctx, action, callId, arguments, timeout)
		var failed *MCPToolError
		recoverable := m.name == "android-mcp" && action == "observe_ui" &&
			errors.As(err, &failed) && failed.Code == "UNSTABLE_SNAPSHOT"
		if !recoverable || attempt == 2 || ctx.Err() != nil {
			if len(previous) > 0 {
				result = fmt.Sprintf("快照采集恢复记录：此前 %d 次采集返回 UNSTABLE_SNAPSHOT，已在同一调用总时限内退避重试；未执行点击或修改权限。\n%s", len(previous), result)
			}
			return result, err
		}
		previous = append(previous, err.Error())
		timer := time.NewTimer(time.Duration(attempt+1) * time.Second)
		select {
		case <-ctx.Done():
			timer.Stop()
			return fmt.Sprintf("快照采集恢复已取消；此前 %d 次采集返回 UNSTABLE_SNAPSHOT。", len(previous)), ctx.Err()
		case <-timer.C:
		}
	}
}

func (m *LocalMCPTool) executeOnce(parent context.Context, action, callId, arguments string, timeout time.Duration) (string, error) {
	if err := parent.Err(); err != nil {
		return "", err
	}
	execCtx, execCancel := context.WithTimeout(parent, timeout)
	defer execCancel()
	argObj := map[string]any{}
	if arguments != "" {
		bytes := []byte(arguments)
		if err := json.Unmarshal(bytes, &argObj); err != nil {
			str := fmt.Sprintf("invalid arguments json")
			fmt.Println("error", err.Error())
			return str, fmt.Errorf("invalid arguments json")
		}
	}
	snapshot, _ := argObj["snapshot_id"].(string)
	if snapshot != "" && m.staleSnapshots[snapshot] && (action == "act_node" || action == "click_node") {
		return "", &MCPToolError{Code: "STALE_SNAPSHOT", Message: "宿主已阻止复用失效快照，操作未发送；请 observe_ui 并在新快照重新确认目标，不能只替换 snapshot_id 或重复旧节点。"}
	}
	callParams := &mcp.CallToolParams{
		Name:      action,
		Arguments: argObj,
	}
	resp, err := m.server.CallTool(execCtx, callParams)
	if err != nil {
		return "", err
	}

	finish := func(content string) (string, error) {
		if !resp.IsError {
			return content, nil
		}
		resultErr := mcpResultError(content)
		if typed, ok := resultErr.(*MCPToolError); ok && typed.Code == "STALE_SNAPSHOT" && snapshot != "" {
			if m.staleSnapshots == nil {
				m.staleSnapshots = make(map[string]bool)
			}
			m.staleSnapshots[snapshot] = true
		}
		return content, resultErr
	}

	StructuredContent := resp.StructuredContent
	if StructuredContent != nil {
		if strContent, ok := StructuredContent.(string); ok {
			return finish(strContent)
		} else if objContent, ok := StructuredContent.(interface{}); ok {
			// Process structured content if needed
			jsonBytes, err := json.Marshal(objContent)
			if err != nil {
				return "", err
			}
			return finish(string(jsonBytes))
		}
	}
	parts := make([]string, 0, len(resp.Content))
	for _, c := range resp.Content {
		switch v := c.(type) {
		case *mcp.TextContent:
			parts = append(parts, v.Text)
		default:
			b, err := json.Marshal(v)
			if err != nil {
				return "", fmt.Errorf("marshal content: %w", err)
			}
			parts = append(parts, string(b))
		}
	}
	return finish(strings.Join(parts, "\n"))
}

func (m *LocalMCPTool) Functions() ([]ToolDescriptor, error) {
	tools := []ToolDescriptor{}
	listCtx, listCancel := context.WithTimeout(context.Background(), time.Duration(5)*time.Minute)
	defer listCancel()
	cursor := ""
	for {
		resp, err := m.server.ListTools(listCtx, &mcp.ListToolsParams{Cursor: cursor})
		if err != nil {
			return nil, err
		}
		for _, f := range resp.Tools {
			tools = append(tools, ToolDescriptor{
				Name:        f.Name,
				Description: f.Description,
				InputSchema: f.InputSchema,
			})
		}
		if resp.NextCursor == "" {
			break
		}
		cursor = resp.NextCursor
	}
	return tools, nil

}

var knownMCPPlatforms = []string{
	"darwin-arm64",
	"darwin-amd64",
	"linux-arm64",
	"linux-amd64",
	"windows-arm64",
	"windows-amd64",
}

func isRegularFile(path string) bool {
	info, err := os.Stat(path)
	return err == nil && !info.IsDir()
}

func splitMCPCommandPath(command string) (dir, base, stem string, ok bool) {
	if strings.Contains(command, "${") {
		return "", "", "", false
	}
	idx := strings.LastIndexAny(command, `/\`)
	if idx < 0 {
		return "", "", "", false
	}
	dir = command[:idx+1]
	base = command[idx+1:]
	if base == "" {
		return "", "", "", false
	}
	stem = base
	lower := strings.ToLower(stem)
	for _, ext := range []string{".exe", ".cmd", ".bat"} {
		if strings.HasSuffix(lower, ext) {
			stem = stem[:len(stem)-len(ext)]
			break
		}
	}
	return dir, base, stem, stem != ""
}

func hasKnownPlatformSuffix(stem string) bool {
	for _, platform := range knownMCPPlatforms {
		if strings.HasSuffix(stem, "-"+platform) {
			return true
		}
	}
	return false
}

// ResolveMCPCommand maps a generic path like ./tools/android-mcp/android-mcp
// to a sibling <stem>-<goos>-<goarch>[.exe] binary when present on disk.
func ResolveMCPCommand(command, goos, goarch string) string {
	dir, base, stem, ok := splitMCPCommandPath(command)
	if !ok {
		return command
	}
	if hasKnownPlatformSuffix(stem) {
		if goos == "windows" && !strings.EqualFold(filepath.Ext(base), ".exe") && isRegularFile(dir+stem+".exe") {
			return dir + stem + ".exe"
		}
		return command
	}
	target := fmt.Sprintf("%s%s-%s-%s", dir, stem, goos, goarch)
	if goos == "windows" {
		target += ".exe"
	}
	if isRegularFile(target) {
		return target
	}
	if goos == "windows" && filepath.Ext(base) == "" {
		for _, ext := range []string{".exe", ".cmd"} {
			if isRegularFile(dir + stem + ext) {
				return dir + stem + ext
			}
		}
	}
	return command
}

func resolveMCPExecutable(name, command, goos, goarch string) (string, error) {
	resolved := ResolveMCPCommand(command, goos, goarch)
	if resolved != command {
		return resolved, nil
	}
	dir, _, stem, ok := splitMCPCommandPath(command)
	if !ok || hasKnownPlatformSuffix(stem) {
		return command, nil
	}
	var available []string
	for _, platform := range knownMCPPlatforms {
		candidate := dir + stem + "-" + platform
		if strings.HasPrefix(platform, "windows-") {
			candidate += ".exe"
		}
		if isRegularFile(candidate) {
			available = append(available, platform)
		}
	}
	if len(available) > 0 {
		expected := fmt.Sprintf("%s%s-%s-%s", dir, stem, goos, goarch)
		if goos == "windows" {
			expected += ".exe"
		}
		return "", fmt.Errorf("local MCP %q has no prebuilt binary for %s/%s (expected %s; available: %s)",
			name, goos, goarch, expected, strings.Join(available, ", "))
	}
	return command, nil
}

func newMCPTool(toolManager *ToolManager, name, command string, args ...string) (*LocalMCPTool, error) {
	command = toolManager.Workspace().Encode(command)
	var err error
	command, err = resolveMCPExecutable(name, command, runtime.GOOS, runtime.GOARCH)
	if err != nil {
		return nil, err
	}
	args = append([]string(nil), args...)
	for i := range args {
		args[i] = toolManager.Workspace().Encode(args[i])
	}

	tool := &LocalMCPTool{
		name:    name,
		command: command,
		args:    args,
	}
	err = tool.connect()
	if err != nil {
		return nil, err
	}
	return tool, nil
}
