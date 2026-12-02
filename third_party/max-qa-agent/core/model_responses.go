package core

import (
	"agent/dev"
	"context"
	"database/sql"
	"encoding/json"
	"errors"
	"fmt"
	"strings"
	"time"

	"github.com/openai/openai-go/v3"
	"github.com/openai/openai-go/v3/option"
	"github.com/openai/openai-go/v3/packages/param"
	"github.com/openai/openai-go/v3/responses"
)

const createResponsesRuns = `
CREATE TABLE IF NOT EXISTS responses_runs (
	log_id INTEGER PRIMARY KEY,
	message_id INTEGER UNIQUE,
	assistant TEXT,
	request TEXT NOT NULL,
	response TEXT NOT NULL,
	error TEXT NOT NULL
);
`

// RunResponses is an opt-in alternative to Run. Its successful result must be
// appended by Session.after before the next call, just like Run's result.
// It preserves the existing GUI/plugin protocol; native payloads live in
// responses_runs, while model_logs contains the compatibility projection.
func (mc *ModelClient) RunResponses(data *Snapshot, model string, streaming Streaming) (*ModelResponse, error) {
	return mc.RunResponsesContext(context.Background(), data, model, streaming)
}

func (mc *ModelClient) RunResponsesContext(ctx context.Context, data *Snapshot, model string, streaming Streaming) (*ModelResponse, error) {
	mc.lock.Lock()
	defer mc.lock.Unlock()

	if _, err := mc.indexDb.Exec(createResponsesRuns); err != nil {
		return nil, fmt.Errorf("create responses history: %w", err)
	}
	var request responses.ResponseNewParams
	var compatibilityRequest openai.ChatCompletionNewParams
	compacted, err := compactModelContext(modelHistory(*data.Message()), mc.contextMaxBytes, func(entries []MessageEntry) (int, error) {
		var err error
		request, compatibilityRequest, err = mc.responsesRequestWithEntries(data, model, entries)
		if err != nil {
			return 0, err
		}
		raw, err := request.MarshalJSON()
		return len(raw), err
	})
	if err != nil {
		return nil, err
	}
	if compacted {
		dev.Log("model context compacted; full session history retained")
	}

	client := openai.NewClient(option.WithAPIKey(mc.apiKey), option.WithBaseURL(mc.baseUrl))
	requestTime := time.Now()
	stream := client.Responses.NewStreaming(ctx, request)
	defer stream.Close()

	adapter := responsesStreamAdapter{
		streaming: streaming,
		text:      make(map[string]string),
		calls:     make(map[int64]*responsesStreamCall),
	}
	var result *openai.ChatCompletionAccumulator
	var nativeResponse string
	var runErr error
	for stream.Next() {
		event := stream.Current()
		switch event.Type {
		case "response.completed":
			nativeResponse = event.Response.RawJSON()
			result, runErr = responsesCompletion(event.Response)
			if runErr == nil {
				runErr = adapter.complete(event.Response, result)
			}
		case "response.failed", "response.incomplete":
			nativeResponse = event.Response.RawJSON()
			runErr = fmt.Errorf("%s: %s %s (reason: %s)", event.Type,
				event.Response.Error.Code, event.Response.Error.Message, event.Response.IncompleteDetails.Reason)
		case "error":
			nativeResponse = event.RawJSON()
			runErr = fmt.Errorf("responses error %s: %s", event.Code, event.Message)
		default:
			runErr = adapter.add(event)
		}
		if result != nil || runErr != nil {
			break
		}
	}
	runErr = errors.Join(runErr, stream.Err())
	if runErr == nil && result == nil {
		runErr = errors.New("responses stream ended without response.completed")
	}
	logErr := mc.logResponses(data, request, compatibilityRequest, result, nativeResponse, runErr, requestTime, time.Now())
	if err := errors.Join(runErr, logErr); err != nil {
		return nil, err
	}
	response := ModelResponse(*result)
	return &response, nil
}

func (mc *ModelClient) responsesRequest(data *Snapshot, model string) (responses.ResponseNewParams, openai.ChatCompletionNewParams, error) {
	return mc.responsesRequestWithEntries(data, model, modelHistory(*data.Message()))
}

func (mc *ModelClient) responsesRequestWithEntries(data *Snapshot, model string, entries []MessageEntry) (responses.ResponseNewParams, openai.ChatCompletionNewParams, error) {
	request := responses.ResponseNewParams{
		Model:   model,
		Store:   openai.Bool(false),
		Include: []responses.ResponseIncludable{"reasoning.encrypted_content"},
	}
	compatibility := openai.ChatCompletionNewParams{
		Model: model, Messages: []openai.ChatCompletionMessageParamUnion{},
		Tools: []openai.ChatCompletionToolUnionParam{},
	}
	input := responses.ResponseInputParam{}
	for _, entry := range entries {
		if entry.Removed {
			continue
		}
		message := openai.ChatCompletionMessageParamUnion(entry.Message)
		message, err := mc.addUserImages(message)
		if err != nil {
			return request, compatibility, err
		}
		compatibility.Messages = append(compatibility.Messages, message)
		items, err := mc.responsesInput(entry, message)
		if err != nil {
			return request, compatibility, fmt.Errorf("responses input message %d: %w", entry.ID, err)
		}
		input = append(input, items...)
	}
	request.Input.OfInputItemList = input
	for _, definition := range *data.Tool() {
		tool := openai.ChatCompletionToolUnionParam(definition)
		function := tool.GetFunction()
		if function == nil {
			return request, compatibility, errors.New("responses adapter supports only function tools")
		}
		compatibility.Tools = append(compatibility.Tools, tool)
		request.Tools = append(request.Tools, responses.ToolUnionParam{OfFunction: &responses.FunctionToolParam{
			Name: function.Name, Description: function.Description,
			Parameters: function.Parameters, Strict: function.Strict,
		}})
	}
	if choice := data.ToolChoice(); choice != nil {
		compatibility.ToolChoice = *choice
		switch {
		case choice.OfFunctionToolChoice != nil:
			request.ToolChoice.OfFunctionTool = &responses.ToolChoiceFunctionParam{
				Name: choice.OfFunctionToolChoice.Function.Name,
			}
		case choice.OfAllowedTools != nil || choice.OfCustomToolChoice != nil:
			return request, compatibility, errors.New("responses adapter does not support allowed/custom tool choices")
		case !param.IsOmitted(choice.OfAuto):
			switch choice.OfAuto.Value {
			case "auto", "none", "required":
				request.ToolChoice.OfToolChoiceMode = param.NewOpt(responses.ToolChoiceOptions(choice.OfAuto.Value))
			default:
				return request, compatibility, fmt.Errorf("unsupported tool choice %q", choice.OfAuto.Value)
			}
		}
	}
	return request, compatibility, nil
}

func (mc *ModelClient) responsesInput(entry MessageEntry, message openai.ChatCompletionMessageParamUnion) (responses.ResponseInputParam, error) {
	role := message.GetRole()
	if role != nil && *role == "assistant" {
		var saved, raw string
		err := mc.indexDb.QueryRow("SELECT assistant, response FROM responses_runs WHERE message_id = ?", entry.ID).Scan(&saved, &raw)
		if err != nil && !errors.Is(err, sql.ErrNoRows) {
			return nil, fmt.Errorf("load native response: %w", err)
		}
		if err == nil {
			current, err := message.MarshalJSON()
			if err != nil {
				return nil, err
			}
			if saved != string(current) {
				return nil, errors.New("saved native response does not match assistant history")
			}
			var response responses.Response
			if err := json.Unmarshal([]byte(raw), &response); err != nil {
				return nil, fmt.Errorf("decode native response: %w", err)
			}
			items := make(responses.ResponseInputParam, 0, len(response.Output))
			for _, output := range response.Output {
				var item responses.ResponseInputItemUnion
				if err := json.Unmarshal([]byte(output.RawJSON()), &item); err != nil {
					return nil, fmt.Errorf("decode native output: %w", err)
				}
				items = append(items, item.ToParam())
			}
			return items, nil
		}
	}
	return responsesLegacyInput(message)
}

func responsesLegacyInput(message openai.ChatCompletionMessageParamUnion) (responses.ResponseInputParam, error) {
	raw, err := message.MarshalJSON()
	if err != nil {
		return nil, err
	}
	var value struct {
		Role         string                                      `json:"role"`
		Content      json.RawMessage                             `json:"content"`
		Refusal      string                                      `json:"refusal"`
		ToolCallID   string                                      `json:"tool_call_id"`
		ToolCalls    []openai.ChatCompletionMessageToolCallUnion `json:"tool_calls"`
		Audio        json.RawMessage                             `json:"audio"`
		FunctionCall json.RawMessage                             `json:"function_call"`
	}
	if err := json.Unmarshal(raw, &value); err != nil {
		return nil, err
	}
	present := func(raw json.RawMessage) bool { return len(raw) != 0 && string(raw) != "null" }
	if present(value.Audio) || present(value.FunctionCall) {
		return nil, errors.New("responses adapter does not support audio or legacy function_call messages")
	}
	text := ""
	if present(value.Content) {
		if err := json.Unmarshal(value.Content, &text); err != nil {
			var parts []struct {
				Type     string `json:"type"`
				Text     string `json:"text"`
				ImageURL struct {
					URL string `json:"url"`
				} `json:"image_url"`
			}
			if err := json.Unmarshal(value.Content, &parts); err != nil {
				return nil, fmt.Errorf("decode text content: %w", err)
			}
			content := responses.ResponseInputMessageContentListParam{}
			hasImage := false
			for _, part := range parts {
				switch part.Type {
				case "text":
					text += part.Text
					content = append(content, responses.ResponseInputContentUnionParam{
						OfInputText: &responses.ResponseInputTextParam{Text: part.Text},
					})
				case "image_url":
					if !strings.HasPrefix(part.ImageURL.URL, "data:image/") {
						return nil, errors.New("image input must use an inline image data URL")
					}
					content = append(content, responses.ResponseInputContentUnionParam{
						OfInputImage: &responses.ResponseInputImageParam{
							ImageURL: param.NewOpt(part.ImageURL.URL),
							Detail:   responses.ResponseInputImageDetailAuto,
						},
					})
					hasImage = true
				default:
					return nil, fmt.Errorf("unsupported content part %q", part.Type)
				}
			}
			if value.Role == "user" && hasImage {
				return []responses.ResponseInputItemUnionParam{
					responses.ResponseInputItemParamOfMessage(content, responses.EasyInputMessageRoleUser),
				}, nil
			}
		}
	}
	items := responses.ResponseInputParam{}
	switch value.Role {
	case "user", "system", "developer":
		items = append(items, responses.ResponseInputItemParamOfMessage(text, responses.EasyInputMessageRole(value.Role)))
	case "assistant":
		if value.Refusal != "" {
			return nil, errors.New("legacy assistant refusals require native Responses history")
		}
		if text != "" || len(value.ToolCalls) == 0 {
			items = append(items, responses.ResponseInputItemParamOfMessage(text, responses.EasyInputMessageRoleAssistant))
		}
		for _, call := range value.ToolCalls {
			if call.Type != "function" || call.ID == "" || call.Function.Name == "" || !json.Valid([]byte(call.Function.Arguments)) {
				return nil, errors.New("invalid or unsupported historical tool call")
			}
			items = append(items, responses.ResponseInputItemParamOfFunctionCall(call.Function.Arguments, call.ID, call.Function.Name))
		}
	case "tool":
		if value.ToolCallID == "" {
			return nil, errors.New("tool output is missing tool_call_id")
		}
		item := responses.ResponseInputItemParamOfFunctionCallOutput(text)
		item.OfFunctionCallOutput.CallID = openai.String(value.ToolCallID)
		items = append(items, item)
	default:
		return nil, fmt.Errorf("unsupported message role %q", value.Role)
	}
	return items, nil
}

func responsesCompletion(response responses.Response) (*openai.ChatCompletionAccumulator, error) {
	if response.ID == "" || response.Status != "completed" {
		return nil, fmt.Errorf("invalid completed response: id=%q status=%q", response.ID, response.Status)
	}
	message := openai.ChatCompletionMessage{Role: "assistant"}
	seenCalls := make(map[string]bool)
	for _, item := range response.Output {
		switch item.Type {
		case "reasoning":
			// Preserved in responses_runs and replayed without conversion.
		case "message":
			output := item.AsMessage()
			if output.Status != "completed" {
				return nil, fmt.Errorf("incomplete output message %q", output.ID)
			}
			for _, part := range output.Content {
				switch part.Type {
				case "output_text":
					message.Content += part.Text
				case "refusal":
					message.Refusal += part.Refusal
				default:
					return nil, fmt.Errorf("unsupported response content %q", part.Type)
				}
			}
		case "function_call":
			call := item.AsFunctionCall()
			if call.CallID == "" || call.Name == "" || !json.Valid([]byte(call.Arguments)) ||
				(call.Status != "" && call.Status != "completed") || seenCalls[call.CallID] {
				return nil, fmt.Errorf("invalid or duplicate function call %q", call.CallID)
			}
			seenCalls[call.CallID] = true
			message.ToolCalls = append(message.ToolCalls, openai.ChatCompletionMessageToolCallUnion{
				ID: call.CallID, Type: "function",
				Function: openai.ChatCompletionMessageFunctionToolCallFunction{Name: call.Name, Arguments: call.Arguments},
			})
		default:
			return nil, fmt.Errorf("unsupported response output %q", item.Type)
		}
	}
	if message.Content == "" && message.Refusal == "" && len(message.ToolCalls) == 0 {
		return nil, errors.New("completed response has no message, refusal or function call")
	}
	reason := "stop"
	if len(message.ToolCalls) != 0 {
		reason = "tool_calls"
	}
	return &openai.ChatCompletionAccumulator{ChatCompletion: openai.ChatCompletion{
		ID: response.ID, Model: response.Model, Created: int64(response.CreatedAt),
		Choices: []openai.ChatCompletionChoice{{Index: 0, FinishReason: reason, Message: message}},
		Usage: openai.CompletionUsage{
			PromptTokens: response.Usage.InputTokens, CompletionTokens: response.Usage.OutputTokens,
			TotalTokens: response.Usage.TotalTokens,
			PromptTokensDetails: openai.CompletionUsagePromptTokensDetails{
				CachedTokens:     response.Usage.InputTokensDetails.CachedTokens,
				CacheWriteTokens: response.Usage.InputTokensDetails.CacheWriteTokens,
			},
			CompletionTokensDetails: openai.CompletionUsageCompletionTokensDetails{
				ReasoningTokens: response.Usage.OutputTokensDetails.ReasoningTokens,
			},
		},
	}}, nil
}

type responsesStreamCall struct {
	index     int64
	callID    string
	name      string
	arguments string
}

type responsesStreamAdapter struct {
	streaming Streaming
	id        string
	model     string
	created   int64
	text      map[string]string
	calls     map[int64]*responsesStreamCall
}

func (s *responsesStreamAdapter) emit(delta openai.ChatCompletionChunkChoiceDelta) error {
	if s.id == "" {
		return errors.New("responses delta received before response identity")
	}
	if s.streaming != nil {
		s.streaming(ModelChunk(openai.ChatCompletionChunk{
			ID: s.id, Model: s.model, Created: s.created,
			Choices: []openai.ChatCompletionChunkChoice{{Index: 0, Delta: delta}},
		}))
	}
	return nil
}

func (s *responsesStreamAdapter) add(event responses.ResponseStreamEventUnion) error {
	switch event.Type {
	case "response.created":
		s.id, s.model, s.created = event.Response.ID, event.Response.Model, int64(event.Response.CreatedAt)
	case "response.output_text.delta", "response.refusal.delta":
		key := fmt.Sprintf("%d:%d:%s", event.OutputIndex, event.ContentIndex, event.Type)
		s.text[key] += event.Delta
		delta := openai.ChatCompletionChunkChoiceDelta{Content: event.Delta}
		if event.Type == "response.refusal.delta" {
			delta.Content, delta.Refusal = "", event.Delta
		}
		return s.emit(delta)
	case "response.output_item.added", "response.output_item.done":
		if event.Item.Type == "function_call" {
			return s.function(event.OutputIndex, event.Item)
		}
	case "response.function_call_arguments.delta":
		// output_index is stable within a stream; gateway item IDs may be rewritten.
		call := s.calls[event.OutputIndex]
		if call == nil {
			return fmt.Errorf("function arguments at output %d have no matching function item", event.OutputIndex)
		}
		call.arguments += event.Delta
		return s.emit(openai.ChatCompletionChunkChoiceDelta{ToolCalls: []openai.ChatCompletionChunkChoiceDeltaToolCall{{
			Index: call.index, Function: openai.ChatCompletionChunkChoiceDeltaToolCallFunction{Arguments: event.Delta},
		}}})
	}
	return nil
}

func (s *responsesStreamAdapter) function(outputIndex int64, item responses.ResponseOutputItemUnion) error {
	function := item.AsFunctionCall()
	call := s.calls[outputIndex]
	if call == nil {
		if function.CallID == "" || function.Name == "" {
			return errors.New("function output item is missing call_id or name")
		}
		call = &responsesStreamCall{index: int64(len(s.calls)), callID: function.CallID, name: function.Name}
		s.calls[outputIndex] = call
		if err := s.emit(openai.ChatCompletionChunkChoiceDelta{ToolCalls: []openai.ChatCompletionChunkChoiceDeltaToolCall{{
			Index: call.index, ID: call.callID, Type: "function",
			Function: openai.ChatCompletionChunkChoiceDeltaToolCallFunction{Name: call.name},
		}}}); err != nil {
			return err
		}
	}
	if call.callID != function.CallID {
		return fmt.Errorf("function output %d changed call_id from %q to %q", outputIndex, call.callID, function.CallID)
	}
	if call.name != function.Name {
		return fmt.Errorf("function output %d changed name from %q to %q", outputIndex, call.name, function.Name)
	}
	if !strings.HasPrefix(function.Arguments, call.arguments) {
		return fmt.Errorf("function arguments at output %d disagree with streamed arguments", outputIndex)
	}
	delta := strings.TrimPrefix(function.Arguments, call.arguments)
	call.arguments = function.Arguments
	if delta != "" {
		return s.emit(openai.ChatCompletionChunkChoiceDelta{ToolCalls: []openai.ChatCompletionChunkChoiceDeltaToolCall{{
			Index: call.index, Function: openai.ChatCompletionChunkChoiceDeltaToolCallFunction{Arguments: delta},
		}}})
	}
	return nil
}

func (s *responsesStreamAdapter) complete(response responses.Response, result *openai.ChatCompletionAccumulator) error {
	if s.id == "" {
		s.id = response.ID
	} else if s.id != response.ID {
		// Gateways can replace provisional IDs; GUI chunks still need one stable ID.
		dev.Log("responses ID changed at completion; preserving stream identity")
	}
	s.model, s.created = response.Model, int64(response.CreatedAt)
	for outputIndex, item := range response.Output {
		switch item.Type {
		case "function_call":
			if err := s.function(int64(outputIndex), item); err != nil {
				return err
			}
		case "message":
			message := item.AsMessage()
			for contentIndex, part := range message.Content {
				kind, full := "response.output_text.delta", part.Text
				if part.Type == "refusal" {
					kind, full = "response.refusal.delta", part.Refusal
				}
				key := fmt.Sprintf("%d:%d:%s", outputIndex, contentIndex, kind)
				if !strings.HasPrefix(full, s.text[key]) {
					return errors.New("completed text disagrees with streamed text")
				}
				suffix := strings.TrimPrefix(full, s.text[key])
				if suffix != "" {
					delta := openai.ChatCompletionChunkChoiceDelta{Content: suffix}
					if part.Type == "refusal" {
						delta.Content, delta.Refusal = "", suffix
					}
					if err := s.emit(delta); err != nil {
						return err
					}
				}
			}
		}
	}
	if s.streaming != nil {
		s.streaming(ModelChunk(openai.ChatCompletionChunk{
			ID: s.id, Model: s.model, Created: s.created, Usage: result.Usage,
			Choices: []openai.ChatCompletionChunkChoice{{Index: 0, FinishReason: result.Choices[0].FinishReason}},
		}))
	}
	return nil
}

func (mc *ModelClient) logResponses(data *Snapshot, request responses.ResponseNewParams, compatibility openai.ChatCompletionNewParams,
	result *openai.ChatCompletionAccumulator, native string, runErr error, start, end time.Time) (err error) {
	nativeRequest, err := request.MarshalJSON()
	if err != nil {
		return fmt.Errorf("serialize responses request: %w", err)
	}
	compatibilityRequest, err := compatibility.MarshalJSON()
	if err != nil {
		return fmt.Errorf("serialize compatibility request: %w", err)
	}
	logged := result
	if logged == nil {
		logged = &openai.ChatCompletionAccumulator{ChatCompletion: openai.ChatCompletion{Choices: []openai.ChatCompletionChoice{}}}
	}
	compatibilityResponse, err := json.Marshal(logged)
	if err != nil {
		return fmt.Errorf("serialize compatibility response: %w", err)
	}
	var messageID any
	var assistant any
	if runErr == nil {
		serialized, err := logged.Choices[0].Message.ToParam().MarshalJSON()
		if err != nil {
			return fmt.Errorf("serialize response assistant: %w", err)
		}
		// Session.after allocates the next snapshot ID immediately after Run.
		messageID, assistant = data.messageIndex, string(serialized)
	}
	if native == "" {
		native = "null"
	}
	errorText := ""
	if runErr != nil {
		errorText = runErr.Error()
	}
	tx, err := mc.indexDb.Begin()
	if err != nil {
		return fmt.Errorf("begin responses log: %w", err)
	}
	defer func() {
		if rollbackErr := tx.Rollback(); rollbackErr != nil && !errors.Is(rollbackErr, sql.ErrTxDone) {
			err = errors.Join(err, fmt.Errorf("rollback responses log: %w", rollbackErr))
		}
	}()
	inserted, err := tx.Exec("INSERT INTO model_logs (request, response, request_time, response_time) VALUES (?, ?, ?, ?)",
		compatibilityRequest, compatibilityResponse, start, end)
	if err != nil {
		return fmt.Errorf("insert compatibility log: %w", err)
	}
	id, err := inserted.LastInsertId()
	if err != nil {
		return fmt.Errorf("read responses log ID: %w", err)
	}
	_, err = tx.Exec("INSERT INTO responses_runs (log_id, message_id, assistant, request, response, error) VALUES (?, ?, ?, ?, ?, ?)",
		id, messageID, assistant, string(nativeRequest), native, errorText)
	if err != nil {
		return fmt.Errorf("insert native responses log: %w", err)
	}
	if err := tx.Commit(); err != nil {
		return fmt.Errorf("commit responses log: %w", err)
	}
	return nil
}
