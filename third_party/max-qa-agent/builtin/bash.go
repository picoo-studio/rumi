package builtin

import (
	"agent/core"
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"os/exec"
	"strings"
	"time"
)

type BashTool struct {
	toolManager *core.ToolManager
}

func (bashTool *BashTool) NameSpace() string {
	return "bash"
}

func (bashTool *BashTool) Run(inputData string, timeout time.Duration) string {
	return bashTool.RunContext(context.Background(), inputData, timeout)
}

func (bashTool *BashTool) RunContext(parent context.Context, inputData string, timeout time.Duration) string {
	result, err := bashTool.runContext(parent, inputData, timeout)
	if err != nil {
		return strings.TrimSpace(result + "\n" + err.Error())
	}
	return result
}

func (bashTool *BashTool) runContext(parent context.Context, inputData string, timeout time.Duration) (string, error) {
	params := BashRunParams{}
	if err := json.Unmarshal([]byte(inputData), &params); err != nil {
		return "", err
	}
	if strings.TrimSpace(params.Command) == "" {
		return "", fmt.Errorf("command must not be empty")
	}
	if params.TimeoutSeconds < 0 || params.TimeoutSeconds > 600 {
		return "", fmt.Errorf("timeout_seconds must be between 0 and 600")
	}
	if params.TimeoutSeconds > 0 {
		timeout = time.Duration(params.TimeoutSeconds) * time.Second
	}

	ctx, cancel := context.WithTimeout(parent, timeout)
	defer cancel()

	command := params.Command
	arguments := params.Arguments
	if len(arguments) == 0 && strings.ContainsAny(command, " \t\n") {
		arguments = []string{"-c", command}
		command = "sh"
	}

	output := &limitedOutput{limit: maxOutputBytes}
	cmd := exec.CommandContext(ctx, command, arguments...)
	configureCommandCancellation(cmd)
	cmd.WaitDelay = time.Second
	cmd.Dir = bashTool.toolManager.Workspace().SessionUserDir()
	cmd.Stdout = output
	cmd.Stderr = output
	err := cmd.Run()
	result := output.String()
	if err != nil {
		if ctx.Err() != nil {
			return result, ctx.Err()
		}
		if result != "" {
			return result, err
		}
		return "", err
	}
	return result, nil
}

func (bashTool *BashTool) Execute(action, callId, arguments string, timeout time.Duration) (string, error) {
	return bashTool.ExecuteContext(context.Background(), action, callId, arguments, timeout)
}

func (bashTool *BashTool) ExecuteContext(ctx context.Context, action, callId, arguments string, timeout time.Duration) (string, error) {
	if "run" == action {
		return bashTool.runContext(ctx, arguments, timeout)
	}
	return "", fmt.Errorf("unknown bash action %q", action)
}

func (bashTool *BashTool) Functions() ([]core.ToolDescriptor, error) {
	return []core.ToolDescriptor{
		{
			Name:        "run",
			Description: "Run a bounded shell command in the session user directory. Output returns on completion, not live. Nonzero exit/timeout returns an error. Cancellation kills the owned process group on Unix. For downloads/installers use explicit timeout_seconds (maximum 600), noninteractive flags and direct arguments; do not hide status with tail/echo pipelines.",
			InputSchema: map[string]any{
				"type": "object",
				"properties": map[string]any{
					"command": map[string]any{
						"type": "string",
					},
					"arguments": map[string]any{
						"type":  "array",
						"items": map[string]any{"type": "string"},
					},
					"timeout_seconds": map[string]any{"type": "integer", "minimum": 1, "maximum": 600},
				},
				"required":             []string{"command"},
				"additionalProperties": false,
			},
		},
	}, nil
}

func (bashTool *BashTool) Close() {
}

const maxOutputBytes = 16 * 1024

type BashRunParams struct {
	Command        string   `json:"command"`
	Arguments      []string `json:"arguments"`
	TimeoutSeconds int      `json:"timeout_seconds,omitempty"`
}

type limitedOutput struct {
	buffer    bytes.Buffer
	limit     int
	total     int64
	truncated bool
}

func (o *limitedOutput) Write(data []byte) (int, error) {
	o.total += int64(len(data))
	remaining := o.limit - o.buffer.Len()
	if remaining > 0 {
		if len(data) > remaining {
			o.buffer.Write(data[:remaining])
		} else {
			o.buffer.Write(data)
		}
	}
	if o.total > int64(o.limit) {
		o.truncated = true
	}
	return len(data), nil
}

func (o *limitedOutput) String() string {
	text := strings.ToValidUTF8(o.buffer.String(), "\uFFFD")
	if !o.truncated {
		return text
	}
	return fmt.Sprintf(
		"%s\n\n[output truncated: showing first %d of %d bytes; narrow the command or inspect a smaller range]",
		text,
		o.buffer.Len(),
		o.total,
	)
}

func NewBashTool(toolManager *core.ToolManager) *BashTool {
	return &BashTool{
		toolManager: toolManager,
	}
}
