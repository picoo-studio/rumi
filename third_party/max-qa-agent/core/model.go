package core

import (
	"agent/dev"
	"context"
	"database/sql"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"path/filepath"
	"strings"
	"sync"
	"time"

	_ "github.com/glebarez/go-sqlite"
	"github.com/openai/openai-go/v3"
	"github.com/openai/openai-go/v3/option"
	"github.com/openai/openai-go/v3/packages/ssestream"
)

const CREATE_TABLE = `
CREATE TABLE IF NOT EXISTS model_logs (
	id INTEGER PRIMARY KEY AUTOINCREMENT,
	timestamp DATETIME DEFAULT CURRENT_TIMESTAMP,
	request TEXT,
	response TEXT,
	request_time DATETIME,
	response_time DATETIME
);
`

func newModelClient(workspace *Workspace, apiKey, baseUrl string, models []string, isChatModel bool) ModelClient {
	mc := ModelClient{
		apiKey:      apiKey,
		baseUrl:     baseUrl,
		models:      models,
		workspace:   workspace,
		lock:        &sync.Mutex{},
		IsChatModel: isChatModel,
	}

	indexDb, err := sql.Open("sqlite", filepath.Join(workspace.SessionDir(), "model_logs.db"))
	if err != nil {
		panic(fmt.Errorf("open index db: %w", err))
	}
	_, err = indexDb.Exec(CREATE_TABLE)
	if err != nil {
		panic(fmt.Errorf("create table: %w", err))
	}
	mc.indexDb = indexDb

	return mc
}

/**
只负责模型调用，不负责任何状态托管
*/

type ModelClient struct {
	apiKey          string
	baseUrl         string
	models          []string
	nonStreamModels []string
	workspace       *Workspace
	indexDb         *sql.DB
	lock            *sync.Mutex
	IsChatModel     bool
	contextMaxBytes int
}

// streamingDisabled 判断该模型是否改走非流式请求。
// 部分供应商（如 WorkBuddy 的 deepseek 通道）在流式转发时不复用前缀缓存：
// 同一请求体非流式缓存命中 99%，流式仅 5%~10%，长会话下积分相差数倍。
func (mc *ModelClient) streamingDisabled(model string) bool {
	for _, pattern := range mc.nonStreamModels {
		pattern = strings.TrimSpace(pattern)
		if pattern == "" {
			continue
		}
		if pattern == model {
			return true
		}
		if strings.HasSuffix(pattern, "*") && strings.HasPrefix(model, strings.TrimSuffix(pattern, "*")) {
			return true
		}
	}
	return false
}

func (m *ModelClient) log(acc openai.ChatCompletionAccumulator, param openai.ChatCompletionNewParams, requestTime, responseTime time.Time) {
	request, err := param.MarshalJSON()
	response, err := json.Marshal(acc)
	_, err = m.indexDb.Exec(
		"INSERT INTO model_logs (request, response, request_time, response_time) VALUES (?, ?, ?, ?)",
		request,
		response,
		requestTime,
		responseTime,
	)
	if err != nil {
		panic(fmt.Errorf("insert log paths: %w", err))
	}
	input := len(request)
	output := len(response)
	dev.Log(fmt.Sprintf("context size: %.2f KiB", float64(input+output)/1024), " request_time:", requestTime, " response_time:", responseTime)
}

func (mc *ModelClient) Run(data *Snapshot, model string, streaming Streaming) (*ModelResponse, error) {
	return mc.RunContext(context.Background(), data, model, streaming)
}

func (mc *ModelClient) RunContext(ctx context.Context, data *Snapshot, model string, streaming Streaming) (*ModelResponse, error) {
	mc.lock.Lock()
	defer mc.lock.Unlock()
	entries := modelHistory(*data.Message())
	var openaiParam openai.ChatCompletionNewParams
	selected, err := compactModelContext(entries, mc.contextMaxBytes, func(entries []MessageEntry) (int, error) {
		var err error
		openaiParam, err = mc.chatRequest(data, model, entries)
		if err != nil {
			return 0, err
		}
		raw, err := openaiParam.MarshalJSON()
		return len(raw), err
	})
	if err != nil {
		return nil, err
	}
	if selected {
		dev.Log("model context compacted; full session history retained")
	}
	var client = openai.NewClient(
		option.WithAPIKey(mc.apiKey),
		option.WithBaseURL(mc.baseUrl),
	)
	requestTime := time.Now()
	if mc.streamingDisabled(model) {
		return mc.runCompletion(ctx, client, model, openaiParam, requestTime, streaming)
	}
	var firstErr error
	for attempt := 0; attempt < 2; attempt++ {
		if streaming != nil {
			streaming(ModelChunk(openai.ChatCompletionChunk{ID: "host-model-attempt-start"}))
		}
		stream := client.Chat.Completions.NewStreaming(ctx, openaiParam)
		acc := openai.ChatCompletionAccumulator{}
		for stream.Next() {
			chunk := stream.Current()
			if len(chunk.Choices) > 0 {
				acc.AddChunk(chunk)
			}
			acc.Usage.CompletionTokens += chunk.Usage.CompletionTokens
			acc.Usage.PromptTokens += chunk.Usage.PromptTokens
			acc.Usage.TotalTokens += chunk.Usage.TotalTokens
			if streaming != nil {
				streaming(ModelChunk(chunk))
			}
		}
		err = stream.Err()
		stream.Close()
		mc.log(acc, openaiParam, requestTime, time.Now())
		if err == nil && (len(acc.Choices) == 0 || acc.Choices[0].FinishReason == "") {
			err = errIncompleteModelStream
		}
		if err == nil {
			resp := ModelResponse(acc)
			return &resp, nil
		}
		if attempt != 0 || ctx.Err() != nil || !retryableModelStreamError(err) {
			return nil, errors.Join(firstErr, err)
		}
		firstErr = err
		if streaming != nil {
			streaming(ModelChunk(openai.ChatCompletionChunk{
				ID: "host-model-attempt-retry",
				Choices: []openai.ChatCompletionChunkChoice{{Index: 0, Delta: openai.ChatCompletionChunkChoiceDelta{
					Role: "assistant", Content: "模型连接中断，正在重试本次模型请求；未执行不完整响应中的工具调用。",
				}}},
			}))
		}
		timer := time.NewTimer(time.Second)
		select {
		case <-ctx.Done():
			timer.Stop()
			return nil, errors.Join(firstErr, ctx.Err())
		case <-timer.C:
		}
		requestTime = time.Now()
	}
	return nil, firstErr
}

var errIncompleteModelStream = errors.New("model stream ended without a finish reason")

func retryableModelStreamError(err error) bool {
	if errors.Is(err, io.ErrUnexpectedEOF) || errors.Is(err, errIncompleteModelStream) {
		return true
	}
	var streamErr *ssestream.StreamError
	if !errors.As(err, &streamErr) {
		return false
	}
	var event struct {
		Error struct {
			Message string `json:"message"`
			Code    string `json:"code"`
		} `json:"error"`
	}
	if json.Unmarshal(streamErr.Event.Data, &event) != nil {
		return false
	}
	return event.Error.Code == "500" &&
		strings.Contains(event.Error.Message, "litellm.APIConnectionError") &&
		strings.Contains(event.Error.Message, "Response payload is not completed") &&
		strings.Contains(event.Error.Message, "TransferEncodingError")
}

// runCompletion 用一次非流式请求完成本轮模型调用，再把完整内容作为单个 chunk
// 交给 streaming 回调，保持 GUI 与插件协议不变（只是不再逐字输出）。
func (mc *ModelClient) runCompletion(ctx context.Context, client openai.Client, model string,
	param openai.ChatCompletionNewParams, requestTime time.Time, streaming Streaming) (*ModelResponse, error) {
	completion, err := client.Chat.Completions.New(ctx, param)
	if err != nil {
		return nil, err
	}
	responseTime := time.Now()
	acc := openai.ChatCompletionAccumulator{}
	acc.ChatCompletion = *completion
	mc.log(acc, param, requestTime, responseTime)
	if streaming != nil && len(completion.Choices) > 0 {
		choice := completion.Choices[0]
		streaming(ModelChunk(openai.ChatCompletionChunk{
			ID:      completion.ID,
			Created: completion.Created,
			Model:   completion.Model,
			Usage:   completion.Usage,
			Choices: []openai.ChatCompletionChunkChoice{{
				Index:        choice.Index,
				FinishReason: choice.FinishReason,
				Delta: openai.ChatCompletionChunkChoiceDelta{
					Role:    "assistant",
					Content: choice.Message.Content,
				},
			}},
		}))
	}
	resp := ModelResponse(acc)
	return &resp, nil
}

func (mc *ModelClient) chatRequest(data *Snapshot, model string, entries []MessageEntry) (openai.ChatCompletionNewParams, error) {
	messages := make([]openai.ChatCompletionMessageParamUnion, 0)
	for _, msg := range entries {
		if msg.Removed {
			continue
		}
		message, err := mc.addUserImages(openai.ChatCompletionMessageParamUnion(msg.Message))
		if err != nil {
			return openai.ChatCompletionNewParams{}, err
		}
		messages = append(messages, message)
	}
	tools := make([]openai.ChatCompletionToolUnionParam, 0)
	toolsData := *data.Tool()

	for _, tool := range toolsData {
		tools = append(tools, openai.ChatCompletionToolUnionParam(tool))
	}
	return openai.ChatCompletionNewParams{
		Messages:   messages,
		Model:      model,
		Tools:      tools,
		ToolChoice: *data.ToolChoice(),
	}, nil
}

func (mc *ModelClient) Close() {
	if mc.indexDb != nil {
		mc.indexDb.Close()
	}
}
