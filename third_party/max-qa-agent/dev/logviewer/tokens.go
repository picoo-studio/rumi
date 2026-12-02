package logviewer

import (
	"bytes"
	"crypto/sha256"
	"encoding/json"
	"fmt"
	"strings"

	"github.com/tiktoken-go/tokenizer"
)

type TokenCount struct {
	Value   int64  `json:"value"`
	Source  string `json:"source"`
	Partial bool   `json:"partial"`
}

type TokenAccounting struct {
	Input           *TokenCount    `json:"input"`
	Output          *TokenCount    `json:"output"`
	CachedInput     *int64         `json:"cached_input"`
	CacheWriteInput *int64         `json:"cache_write_input"`
	Reasoning       *int64         `json:"reasoning"`
	UnpricedInput   bool           `json:"unpriced_input"`
	UnpricedOutput  bool           `json:"unpriced_output"`
	Estimate        *TokenEstimate `json:"estimate,omitempty"`
	Warnings        []string       `json:"warnings"`
}

type TokenEstimate struct {
	Encoding       string           `json:"encoding"`
	Proxy          bool             `json:"proxy"`
	Messages       int64            `json:"messages"`
	Tools          int64            `json:"tools"`
	ResponseFormat int64            `json:"response_format"`
	Framing        int64            `json:"framing"`
	Roles          map[string]int64 `json:"roles"`
}

func readTokenUsage(raw json.RawMessage) (*Usage, *TokenAccounting, error) {
	accounting := &TokenAccounting{Warnings: []string{}}
	if len(raw) == 0 || bytes.Equal(bytes.TrimSpace(raw), []byte("null")) {
		return nil, accounting, nil
	}
	var data struct {
		Prompt        *int64 `json:"prompt_tokens"`
		Completion    *int64 `json:"completion_tokens"`
		Total         *int64 `json:"total_tokens"`
		Input         *int64 `json:"input_tokens"`
		Output        *int64 `json:"output_tokens"`
		CacheHit      *int64 `json:"prompt_cache_hit_tokens"`
		CacheRead     *int64 `json:"cache_read_input_tokens"`
		CacheCreate   *int64 `json:"cache_creation_input_tokens"`
		PromptDetails struct {
			Cached *int64 `json:"cached_tokens"`
			Write  *int64 `json:"cache_write_tokens"`
			Audio  *int64 `json:"audio_tokens"`
			Image  *int64 `json:"image_tokens"`
		} `json:"prompt_tokens_details"`
		InputDetails struct {
			Cached *int64 `json:"cached_tokens"`
			Audio  *int64 `json:"audio_tokens"`
			Image  *int64 `json:"image_tokens"`
		} `json:"input_tokens_details"`
		CompletionDetails struct {
			Reasoning *int64 `json:"reasoning_tokens"`
			Audio     *int64 `json:"audio_tokens"`
			Image     *int64 `json:"image_tokens"`
		} `json:"completion_tokens_details"`
		OutputDetails struct {
			Reasoning *int64 `json:"reasoning_tokens"`
			Audio     *int64 `json:"audio_tokens"`
			Image     *int64 `json:"image_tokens"`
		} `json:"output_tokens_details"`
	}
	if err := json.Unmarshal(raw, &data); err != nil {
		return nil, accounting, fmt.Errorf("usage: %w", err)
	}
	for _, pair := range [][2]*int64{{data.Prompt, data.Input}, {data.Completion, data.Output}} {
		if pair[0] != nil && pair[1] != nil && *pair[0] != *pair[1] {
			return nil, accounting, fmt.Errorf("usage: conflicting input/output token fields")
		}
	}
	input, output := data.Prompt, data.Completion
	if input == nil {
		input = data.Input
	}
	if output == nil {
		output = data.Output
	}
	for _, value := range []*int64{input, output, data.Total} {
		if value != nil && (*value < 0 || *value > 1<<53-1) {
			return nil, accounting, fmt.Errorf("usage: token totals must be non-negative safe integers")
		}
	}
	value := func(number *int64) int64 {
		if number == nil {
			return 0
		}
		return *number
	}
	independentCache := value(data.CacheRead) != 0 || value(data.CacheCreate) != 0
	if independentCache {
		accounting.UnpricedInput = true
		accounting.Warnings = append(accounting.Warnings, "usage 包含独立缓存读写 token，不能假设其包含在输入字段中；保留已上报的部分输入，此供应商缓存合同未支持，输入方向不计价。")
	}
	if value(input) == 0 && value(output) == 0 {
		if value(data.Total) > 0 {
			accounting.Warnings = append(accounting.Warnings, "usage 只有 total_tokens，无法确认输入 / 输出分配，分别使用可用的文本估算。")
		}
		return nil, accounting, nil
	}
	usage := &Usage{PromptTokens: value(input), CompletionTokens: value(output), TotalTokens: value(data.Total)}
	if input != nil {
		accounting.Input = &TokenCount{Value: *input, Source: "reported", Partial: independentCache}
	}
	if output != nil {
		accounting.Output = &TokenCount{Value: *output, Source: "reported"}
	}
	accounting.UnpricedInput = accounting.UnpricedInput || value(data.PromptDetails.Audio) > 0 || value(data.PromptDetails.Image) > 0 ||
		value(data.InputDetails.Audio) > 0 || value(data.InputDetails.Image) > 0
	accounting.UnpricedOutput = value(data.CompletionDetails.Audio) > 0 || value(data.CompletionDetails.Image) > 0 ||
		value(data.OutputDetails.Audio) > 0 || value(data.OutputDetails.Image) > 0
	if input != nil && output != nil && data.Total != nil && *data.Total != *input+*output {
		accounting.Warnings = append(accounting.Warnings, "total_tokens 与输入 + 输出不一致；计价采用各自上报的输入 / 输出，不重复累加总量。")
	}
	cached := data.PromptDetails.Cached
	if cached == nil {
		cached = data.InputDetails.Cached
	}
	if cached == nil {
		cached = data.CacheHit
	}
	write := data.PromptDetails.Write
	if cached != nil || write != nil {
		if input == nil || value(cached) < 0 || value(write) < 0 ||
			value(cached) > value(input) || value(write) > value(input)-value(cached) {
			accounting.Warnings = append(accounting.Warnings, "缓存明细无效或缺少输入总量；不应用缓存折扣，按普通输入参考计价。")
		} else {
			accounting.CachedInput, accounting.CacheWriteInput = cached, write
		}
	}
	reasoning := data.CompletionDetails.Reasoning
	if reasoning == nil {
		reasoning = data.OutputDetails.Reasoning
	}
	if reasoning != nil {
		if output == nil || *reasoning < 0 || *reasoning > *output {
			accounting.Warnings = append(accounting.Warnings, "推理 token 明细无效或缺少输出总量；不额外累加推理 token。")
		} else {
			accounting.Reasoning = reasoning
		}
	}
	return usage, accounting, nil
}

type messageTokenKey struct {
	digest [32]byte
	output bool
}

type countedMessage struct {
	value   int64
	partial bool
	name    bool
}

type encodingCounter struct {
	codec    tokenizer.Codec
	texts    map[[32]byte]int64
	messages map[messageTokenKey]countedMessage
}

type tokenCounter map[tokenizer.Encoding]*encodingCounter

func tokenEncoding(model string) (tokenizer.Encoding, bool) {
	model = strings.ToLower(model)
	for _, family := range []string{"gpt-4o", "chatgpt-4o", "gpt-4.1", "gpt-5", "o1", "o3", "o4"} {
		if model == family || strings.HasPrefix(model, family+"-") {
			return tokenizer.O200kBase, false
		}
	}
	for _, family := range []string{"gpt-4", "gpt-3.5-turbo", "gpt-35-turbo"} {
		if model == family || strings.HasPrefix(model, family+"-") {
			return tokenizer.Cl100kBase, false
		}
	}
	return tokenizer.O200kBase, true
}

func (c tokenCounter) encoding(encoding tokenizer.Encoding) (*encodingCounter, error) {
	if counter := c[encoding]; counter != nil {
		return counter, nil
	}
	codec, err := tokenizer.Get(encoding)
	if err != nil {
		return nil, fmt.Errorf("initialize offline tokenizer: %w", err)
	}
	counter := &encodingCounter{codec: codec, texts: make(map[[32]byte]int64), messages: make(map[messageTokenKey]countedMessage)}
	c[encoding] = counter
	return counter, nil
}

func (c *encodingCounter) text(text string) (int64, error) {
	key := sha256.Sum256([]byte(text))
	if value, ok := c.texts[key]; ok {
		return value, nil
	}
	count, err := c.codec.Count(text)
	if err != nil {
		return 0, fmt.Errorf("count %s tokens: %w", c.codec.GetName(), err)
	}
	c.texts[key] = int64(count)
	return int64(count), nil
}

func (c *encodingCounter) value(value any) (int64, error) {
	if !hasTokenContent(value) {
		return 0, nil
	}
	if text, ok := value.(string); ok {
		return c.text(text)
	}
	raw, err := json.Marshal(value)
	if err != nil {
		return 0, fmt.Errorf("serialize token input: %w", err)
	}
	return c.text(string(raw))
}

// SDK responses serialize unset audio/function_call objects as zero-value fields.
func hasTokenContent(value any) bool {
	switch value := value.(type) {
	case nil:
		return false
	case string:
		return value != ""
	case json.Number:
		return value != "0"
	case float64:
		return value != 0
	case bool:
		return value
	case []any:
		for _, item := range value {
			if hasTokenContent(item) {
				return true
			}
		}
		return false
	case map[string]any:
		for _, item := range value {
			if hasTokenContent(item) {
				return true
			}
		}
		return false
	default:
		return true
	}
}

func (c *encodingCounter) message(message Message, output bool) (countedMessage, error) {
	key := messageTokenKey{digest: message.key, output: output}
	if value, ok := c.messages[key]; ok {
		return value, nil
	}
	var fields map[string]any
	decoder := json.NewDecoder(bytes.NewReader(message.Raw))
	decoder.UseNumber()
	if err := decoder.Decode(&fields); err != nil {
		return countedMessage{}, fmt.Errorf("decode message for token estimation: %w", err)
	}
	result := countedMessage{}
	for name, value := range fields {
		if !hasTokenContent(value) {
			continue
		}
		switch name {
		case "role", "name", "tool_call_id":
			if output {
				continue
			}
			result.name = result.name || name == "name"
		case "content":
			if parts, ok := value.([]any); ok {
				for _, item := range parts {
					part, ok := item.(map[string]any)
					if !ok || (part["type"] != "text" && part["type"] != "input_text" && part["type"] != "output_text") {
						result.partial = true
						continue
					}
					text, ok := part["text"].(string)
					if !ok {
						result.partial = true
						continue
					}
					count, err := c.text(text)
					if err != nil {
						return countedMessage{}, err
					}
					result.value += count
				}
				continue
			}
			if value != nil {
				if _, ok := value.(string); !ok {
					result.partial = true
					continue
				}
			}
		case "tool_calls", "function_call", "refusal", "reasoning", "reasoning_content":
		case "audio", "image", "video", "file":
			result.partial = true
			continue
		case "annotations":
			continue
		default:
			result.partial = true
			continue
		}
		count, err := c.value(value)
		if err != nil {
			return countedMessage{}, err
		}
		result.value += count
	}
	c.messages[key] = result
	return result, nil
}

func populateTokens(round *parsedRound, counters tokenCounter) error {
	accounting := round.summary.Tokens
	if accounting == nil {
		accounting = &TokenAccounting{Warnings: []string{}}
		round.summary.Tokens = accounting
	}
	for _, side := range []struct {
		count    *TokenCount
		messages []Message
		unpriced *bool
	}{
		{accounting.Input, round.messages, &accounting.UnpricedInput},
		{accounting.Output, round.responses, &accounting.UnpricedOutput},
	} {
		if side.count == nil || side.count.Source != "reported" {
			continue
		}
		for _, message := range side.messages {
			var fields struct {
				Content json.RawMessage `json:"content"`
				Audio   any             `json:"audio"`
			}
			if err := json.Unmarshal(message.Raw, &fields); err != nil {
				return fmt.Errorf("inspect reported multimodal tokens: %w", err)
			}
			if hasTokenContent(fields.Audio) {
				*side.unpriced = true
			}
			content := bytes.TrimSpace(fields.Content)
			if len(content) == 0 || content[0] != '[' {
				continue
			}
			var parts []struct {
				Type string `json:"type"`
			}
			if err := json.Unmarshal(content, &parts); err != nil {
				*side.unpriced = true
				continue
			}
			for _, part := range parts {
				if part.Type != "text" && part.Type != "input_text" && part.Type != "output_text" {
					*side.unpriced = true
				}
			}
		}
	}
	if accounting.UnpricedInput || accounting.UnpricedOutput {
		accounting.Warnings = append(accounting.Warnings, "用量包含多模态或独立缓存计费信息，当前普通文本单价不能可靠覆盖；对应方向不计入费用，已有 token 信息仍保留。")
	}
	if accounting.Input != nil && accounting.Output != nil {
		return nil
	}
	encoding, proxy := tokenEncoding(round.summary.Model)
	counter, err := counters.encoding(encoding)
	if err != nil {
		return err
	}
	estimate := &TokenEstimate{Encoding: string(encoding), Proxy: proxy, Roles: make(map[string]int64)}
	accounting.Estimate = estimate
	if proxy {
		accounting.Warnings = append(accounting.Warnings, "该模型未提供匹配的本地分词器，使用 o200k_base 代理估算；不是该模型的准确 token 数。")
	}
	accounting.Warnings = append(accounting.Warnings, "本地 BPE 文本估算，不是计费 usage；消息模板、工具 schema 序列化和隐藏推理可能与服务端不同。")
	if accounting.Input == nil && round.validRequest {
		count := &TokenCount{Source: "estimated"}
		for _, message := range round.messages {
			value, err := counter.message(message, false)
			if err != nil {
				return err
			}
			estimate.Messages += value.value
			estimate.Roles[message.Role] += value.value
			estimate.Framing += 3
			if value.name {
				estimate.Framing++
			}
			count.Partial = count.Partial || value.partial
		}
		estimate.Framing += 3
		var request map[string]any
		decoder := json.NewDecoder(strings.NewReader(round.request))
		decoder.UseNumber()
		if err := decoder.Decode(&request); err != nil {
			return fmt.Errorf("decode request for token estimation: %w", err)
		}
		for _, name := range []string{"tools", "functions", "response_format"} {
			value, exists := request[name]
			if !exists || value == nil {
				continue
			}
			if items, ok := value.([]any); ok && len(items) == 0 {
				continue
			}
			tokens, err := counter.value(value)
			if err != nil {
				return err
			}
			if name == "response_format" {
				estimate.ResponseFormat += tokens
			} else {
				estimate.Tools += tokens
			}
		}
		count.Value = estimate.Messages + estimate.Tools + estimate.ResponseFormat + estimate.Framing
		accounting.Input = count
	}
	if accounting.Output == nil && len(round.responses) > 0 {
		count := &TokenCount{Source: "estimated", Partial: len(round.responses) != len(round.choices)}
		for _, message := range round.responses {
			value, err := counter.message(message, true)
			if err != nil {
				return err
			}
			count.Value += value.value
			count.Partial = count.Partial || value.partial
		}
		accounting.Output = count
	}
	if (accounting.Input != nil && accounting.Input.Partial) || (accounting.Output != nil && accounting.Output.Partial) {
		accounting.Warnings = append(accounting.Warnings, "仅计入可识别的文本；多模态内容、未知消息扩展或损坏的 choice 未计入，费用是不完整的文本参考小计。")
	}
	if accounting.Input == nil || accounting.Output == nil {
		accounting.Warnings = append(accounting.Warnings, "部分请求 / 响应不可读或没有可用 choice，无法估算对应消耗；不会用 0 代替未知值。")
	}
	return nil
}
