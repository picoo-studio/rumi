package core

import (
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"time"

	"github.com/openai/openai-go/v3"
	"github.com/openai/openai-go/v3/packages/param"
)

type Snapshot struct {
	messageIndex     int64
	fs               *Workspace
	message          *[]MessageEntry
	tool             *[]ToolDefinition
	toolChoice       *openai.ChatCompletionToolChoiceOptionUnionParam
	completionTokens int
	promptTokens     int
	totalTokens      int
}

type MessageEntry struct {
	Message   Message
	Timestamp int64
	ID        int64
	Removed   bool
	Role      string
}

type Message openai.ChatCompletionMessageParamUnion

type ModelChunk openai.ChatCompletionChunk

type Streaming func(chunk ModelChunk)

type Result func(acc ModelResponse)

type ModelResponse openai.ChatCompletionAccumulator

type ToolDefinition openai.ChatCompletionToolUnionParam

type ToolCall openai.ChatCompletionMessageToolCallUnion

func NewSnapshot(fs *Workspace) *Snapshot {
	sessionDir := fs.SessionDir()
	if err := os.MkdirAll(sessionDir, os.ModePerm); err != nil {
		panic(fmt.Errorf("create snapshot directory: %w", err))
	}
	s := &Snapshot{
		fs:         fs,
		message:    &[]MessageEntry{},
		tool:       &[]ToolDefinition{},
		toolChoice: &openai.ChatCompletionToolChoiceOptionUnionParam{},
	}
	data, err := os.ReadFile(filepath.Join(sessionDir, "snapshot"))
	if err != nil {
		if os.IsNotExist(err) {
			err = os.WriteFile(filepath.Join(fs.SessionDir(), "snapshot"), []byte("0"), os.ModePerm)
			if err != nil {
				panic(fmt.Errorf("create snapshot file: %w", err))
			}
			data = []byte("0")
		} else {
			panic(fmt.Errorf("read snapshot file: %w", err))
		}
	}
	s.messageIndex, err = strconv.ParseInt(strings.TrimSpace(string(data)), 10, 64)
	if err != nil {
		panic(fmt.Errorf("parse snapshot message index: %w", err))
	}
	return s
}

func (s *Snapshot) MessageIndex() int64 {
	value := s.messageIndex
	s.messageIndex += 1
	err := os.WriteFile(filepath.Join(s.fs.SessionDir(), "snapshot"), []byte(strconv.FormatInt(s.messageIndex, 10)), os.ModePerm)
	if err != nil {
		panic(fmt.Errorf("update snapshot file: %w", err))
	}
	return value
}

func (s *Snapshot) Close() {
	// Implement any necessary cleanup for the snapshot here
}

func (s *Snapshot) NewDeveloperMsg(content string) *MessageEntry {
	return &MessageEntry{
		ID: s.MessageIndex(),
		Message: Message(openai.ChatCompletionMessageParamUnion{
			OfDeveloper: &openai.ChatCompletionDeveloperMessageParam{
				Role:    "developer",
				Content: openai.ChatCompletionDeveloperMessageParamContentUnion{OfString: openai.String(content)},
			},
		}),
		Timestamp: time.Now().Unix(),
		Removed:   false,
		Role:      "developer",
	}
}

func (s *Snapshot) NewUserMsg(content string) MessageEntry {
	return MessageEntry{
		ID: s.MessageIndex(),
		Message: Message(openai.ChatCompletionMessageParamUnion{
			OfUser: &openai.ChatCompletionUserMessageParam{
				Role:    "user",
				Content: openai.ChatCompletionUserMessageParamContentUnion{OfString: openai.String(content)},
			},
		}),
		Timestamp: time.Now().Unix(),
		Removed:   false,
		Role:      "user",
	}

}

func (s *Snapshot) NewToolMsg(content, toolCallID string) MessageEntry {
	return MessageEntry{
		ID: s.MessageIndex(),
		Message: Message(openai.ChatCompletionMessageParamUnion{
			OfTool: &openai.ChatCompletionToolMessageParam{
				Role:       "tool",
				Content:    openai.ChatCompletionToolMessageParamContentUnion{OfString: openai.String(content)},
				ToolCallID: toolCallID,
			},
		}),
		Timestamp: time.Now().Unix(),
		Removed:   false,
		Role:      "tool",
	}
}

func (s *Snapshot) NewAssistant(content Message) MessageEntry {
	role := openai.ChatCompletionMessageParamUnion(content).GetRole()
	if role == nil || *role == "" {
		roleStr := "assistant"
		role = &roleStr
	}
	return MessageEntry{
		ID:        s.MessageIndex(),
		Message:   content,
		Timestamp: time.Now().Unix(),
		Removed:   false,
		Role:      *role,
	}
}

func (s *Snapshot) NewToolDefinition(name, description string, jsonSchema []byte, strict bool) ToolDefinition {
	parameters := openai.FunctionParameters{}
	json.Unmarshal(jsonSchema, &parameters)
	tool := openai.ChatCompletionToolUnionParam{
		OfFunction: &openai.ChatCompletionFunctionToolParam{
			Function: openai.FunctionDefinitionParam{
				Name:        name,
				Description: param.NewOpt(description),
				Parameters:  parameters,
				Strict:      param.NewOpt(strict),
			},
		},
	}
	return ToolDefinition(tool)
}

func (s *Snapshot) Message() *[]MessageEntry {
	return s.message
}

func (s *Snapshot) UpdateMessage(message *[]MessageEntry) {
	s.message = message
}

func (s *Snapshot) Tool() *[]ToolDefinition {
	return s.tool
}

func (s *Snapshot) ToolChoice() *openai.ChatCompletionToolChoiceOptionUnionParam {
	return s.toolChoice
}

func (s *Snapshot) AddMessage(message MessageEntry) {
	if s.message == nil {
		s.message = &[]MessageEntry{}
	}
	*s.message = append(*s.message, message)
}

func (s *Snapshot) AddTool(tool *ToolDefinition) {
	if s.tool == nil {
		s.tool = &[]ToolDefinition{}
	}
	*s.tool = append(*s.tool, *tool)
}

// ResetTools 清空已注入的工具定义，供按场景重新下发时复用同一快照。
func (s *Snapshot) ResetTools() {
	tools := make([]ToolDefinition, 0)
	s.tool = &tools
}

func (s *Snapshot) SetToolChoice(toolChoice *openai.ChatCompletionToolChoiceOptionUnionParam) {
	s.toolChoice = toolChoice
}

func (s *Snapshot) CompletionTokens() int {
	return s.completionTokens
}

func (s *Snapshot) PromptTokens() int {
	return s.promptTokens
}

func (s *Snapshot) TotalTokens() int {
	return s.totalTokens
}

func (s *Snapshot) SetCompletionTokens(completionTokens int) {
	s.completionTokens = completionTokens
}

func (s *Snapshot) SetPromptTokens(promptTokens int) {
	s.promptTokens = promptTokens
}

func (s *Snapshot) SetTotalTokens(totalTokens int) {
	s.totalTokens = totalTokens
}
