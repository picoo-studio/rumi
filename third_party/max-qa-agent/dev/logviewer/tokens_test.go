package logviewer

import (
	"context"
	"database/sql"
	"encoding/json"
	"reflect"
	"strings"
	"testing"

	"github.com/tiktoken-go/tokenizer"
)

func tokenRound(t *testing.T, request, response string) *parsedRound {
	t.Helper()
	round := parseRound(Session{}, logRow{
		id: 1, request: sql.NullString{String: request, Valid: true},
		response: sql.NullString{String: response, Valid: true},
	}, true)
	if err := populateTokens(round, make(tokenCounter)); err != nil {
		t.Fatal(err)
	}
	return round
}

func TestOfflineTokenReferenceVectors(t *testing.T) {
	for _, encoding := range []tokenizer.Encoding{tokenizer.O200kBase, tokenizer.Cl100kBase} {
		counter, err := make(tokenCounter).encoding(encoding)
		if err != nil {
			t.Fatal(err)
		}
		for _, tt := range []struct {
			text string
			want int64
		}{
			{"Hello world!", 3},
			{"antidisestablishmentarianism", 6},
			{"2 + 2 = 4", 7},
			{"", 0},
		} {
			got, err := counter.text(tt.text)
			if err != nil || got != tt.want {
				t.Fatalf("%s %q: got %d, %v; want %d", encoding, tt.text, got, err, tt.want)
			}
		}
		want := int64(8)
		if encoding == tokenizer.Cl100kBase {
			want = 9
		}
		if got, err := counter.text("お誕生日おめでとう"); err != nil || got != want {
			t.Fatalf("%s Unicode vector: %d, %v; want %d", encoding, got, err, want)
		}
	}
}

func TestTokenUsagePresenceAndValidation(t *testing.T) {
	for _, tt := range []struct {
		name        string
		raw         string
		input       *int64
		output      *int64
		cached      *int64
		write       *int64
		reasoning   *int64
		wantError   bool
		wantWarning bool
	}{
		{name: "missing"},
		{name: "null", raw: "null"},
		{name: "zero is not free", raw: `{"prompt_tokens":0,"completion_tokens":0,"total_tokens":0}`},
		{name: "total alone", raw: `{"total_tokens":123}`, wantWarning: true},
		{name: "input only", raw: `{"prompt_tokens":10}`, input: new(int64(10))},
		{name: "reported zero output", raw: `{"prompt_tokens":10,"completion_tokens":0,"total_tokens":10}`, input: new(int64(10)), output: new(int64(0))},
		{name: "reported zero input", raw: `{"prompt_tokens":0,"completion_tokens":2,"total_tokens":2}`, input: new(int64(0)), output: new(int64(2))},
		{name: "details are subsets", raw: `{"prompt_tokens":100,"completion_tokens":20,"total_tokens":120,"prompt_tokens_details":{"cached_tokens":70,"cache_write_tokens":10},"completion_tokens_details":{"reasoning_tokens":12}}`, input: new(int64(100)), output: new(int64(20)), cached: new(int64(70)), write: new(int64(10)), reasoning: new(int64(12))},
		{name: "input output names", raw: `{"input_tokens":8,"output_tokens":3,"input_tokens_details":{"cached_tokens":4},"output_tokens_details":{"reasoning_tokens":2}}`, input: new(int64(8)), output: new(int64(3)), cached: new(int64(4)), reasoning: new(int64(2))},
		{name: "cache hit field", raw: `{"prompt_tokens":8,"completion_tokens":2,"prompt_cache_hit_tokens":3}`, input: new(int64(8)), output: new(int64(2)), cached: new(int64(3))},
		{name: "explicit zero cache", raw: `{"prompt_tokens":8,"completion_tokens":2,"prompt_tokens_details":{"cached_tokens":0}}`, input: new(int64(8)), output: new(int64(2)), cached: new(int64(0))},
		{name: "bad cache total", raw: `{"prompt_tokens":8,"completion_tokens":2,"prompt_tokens_details":{"cached_tokens":7,"cache_write_tokens":2}}`, input: new(int64(8)), output: new(int64(2)), wantWarning: true},
		{name: "bad reasoning total", raw: `{"prompt_tokens":8,"completion_tokens":2,"completion_tokens_details":{"reasoning_tokens":3}}`, input: new(int64(8)), output: new(int64(2)), wantWarning: true},
		{name: "independent cache contract", raw: `{"input_tokens":8,"output_tokens":2,"cache_read_input_tokens":50,"cache_creation_input_tokens":10}`, input: new(int64(8)), output: new(int64(2)), wantWarning: true},
		{name: "total inconsistency", raw: `{"prompt_tokens":8,"completion_tokens":2,"total_tokens":50}`, input: new(int64(8)), output: new(int64(2)), wantWarning: true},
		{name: "negative", raw: `{"prompt_tokens":-1,"completion_tokens":2}`, wantError: true},
		{name: "fraction", raw: `{"prompt_tokens":1.5}`, wantError: true},
		{name: "unsafe integer", raw: `{"prompt_tokens":9007199254740992}`, wantError: true},
		{name: "string", raw: `{"prompt_tokens":"10"}`, wantError: true},
		{name: "conflicting fields", raw: `{"prompt_tokens":8,"input_tokens":9}`, wantError: true},
		{name: "wrong shape", raw: `[]`, wantError: true},
	} {
		t.Run(tt.name, func(t *testing.T) {
			usage, got, err := readTokenUsage(json.RawMessage(tt.raw))
			if (err != nil) != tt.wantError {
				t.Fatalf("error: %v; want error %v", err, tt.wantError)
			}
			if got == nil {
				t.Fatal("accounting must always be present")
			}
			for _, side := range []struct {
				got  *TokenCount
				want *int64
			}{{got.Input, tt.input}, {got.Output, tt.output}} {
				if side.want == nil {
					if side.got != nil {
						t.Fatalf("unknown consumption became a number: %+v", side.got)
					}
				} else if side.got == nil || side.got.Value != *side.want || side.got.Source != "reported" {
					t.Fatalf("reported count: %+v, want %d", side.got, *side.want)
				}
			}
			if !reflect.DeepEqual(got.CachedInput, tt.cached) || !reflect.DeepEqual(got.CacheWriteInput, tt.write) ||
				!reflect.DeepEqual(got.Reasoning, tt.reasoning) || (len(got.Warnings) > 0) != tt.wantWarning {
				t.Fatalf("unexpected details: %+v", got)
			}
			if (usage != nil) != (tt.input != nil || tt.output != nil) {
				t.Fatalf("usage presence disagrees with reported consumption: %+v", usage)
			}
		})
	}
}

func TestEstimatedTokensIncludeRealPromptToolsAndAllChoices(t *testing.T) {
	base := `{"model":"gpt-4o-mini","messages":[{"role":"user","content":"Hello world!"}],"tools":[]}`
	response := `{"choices":[{"message":{"role":"assistant","content":"Hi"}},{"message":{"role":"assistant","content":"Hello world!"}}],"usage":{"prompt_tokens":0,"completion_tokens":0,"total_tokens":0}}`
	round := tokenRound(t, base, response)
	tokens := round.summary.Tokens
	if round.summary.Usage != nil || tokens.Input.Value != 10 || tokens.Output.Value != 4 ||
		tokens.Input.Source != "estimated" || tokens.Output.Source != "estimated" ||
		tokens.Estimate.Messages != 4 || tokens.Estimate.Framing != 6 || tokens.Estimate.Proxy ||
		tokens.Estimate.Roles["user"] != 4 || tokens.Input.Partial || tokens.Output.Partial {
		t.Fatalf("unexpected exact estimate: %+v, %+v", tokens, tokens.Estimate)
	}
	request := `{"model":"gpt-4o-mini","messages":[{"role":"developer","content":"Long permanent instructions about development and testing."},{"role":"user","content":"Hello world!"},{"role":"assistant","tool_calls":[{"id":"call-1","type":"function","function":{"name":"lookup","arguments":"{\"query\":\"real request arguments\"}"}}]}],"tools":[{"type":"function","function":{"name":"lookup","description":"Search complete documentation","parameters":{"type":"object","properties":{"query":{"type":"string","description":"Query text"}}}}}],"response_format":{"type":"json_schema","json_schema":{"name":"result","schema":{"type":"object"}}}}`
	withTools := tokenRound(t, request, response).summary.Tokens
	if withTools.Input.Value <= tokens.Input.Value || withTools.Estimate.Tools == 0 ||
		withTools.Estimate.ResponseFormat == 0 || withTools.Estimate.Roles["developer"] == 0 ||
		withTools.Estimate.Roles["assistant"] == 0 || withTools.Output.Value != 4 {
		t.Fatalf("prompt, schema or tool arguments omitted: %+v, %+v", withTools, withTools.Estimate)
	}
	estimate := withTools.Estimate
	if withTools.Input.Value != estimate.Messages+estimate.Tools+estimate.ResponseFormat+estimate.Framing {
		t.Fatal("input estimate components must balance")
	}
	escaped := strings.Replace(base, "Hello world!", `\u0048ello world!`, 1)
	if tokenRound(t, escaped, response).summary.Tokens.Input.Value != 10 {
		t.Fatal("JSON Unicode escape syntax must not inflate visible text token counts")
	}
}

func TestReportedAndEstimatedTokensRemainDistinct(t *testing.T) {
	request := `{"model":"private-alias","messages":[{"role":"user","content":"Hello world!"}]}`
	response := `{"choices":[{"message":{"role":"assistant","content":"Hi"}}],"usage":{"prompt_tokens":123}}`
	tokens := tokenRound(t, request, response).summary.Tokens
	if tokens.Input.Source != "reported" || tokens.Input.Value != 123 || tokens.Output.Source != "estimated" ||
		tokens.Output.Value != 1 || !tokens.Estimate.Proxy || len(tokens.Warnings) < 2 {
		t.Fatalf("partial usage must not erase known totals or hide proxy estimates: %+v", tokens)
	}
	broken := tokenRound(t, `{`, response).summary.Tokens
	if broken.Input.Value != 123 || broken.Output.Value != 1 {
		t.Fatal("reported usage remains usable even with a damaged request")
	}
	unknown := tokenRound(t, `{`, `{`).summary.Tokens
	if unknown.Input != nil || unknown.Output != nil || len(unknown.Warnings) == 0 {
		t.Fatalf("damaged payloads must not become zero cost: %+v", unknown)
	}
	invalid := tokenRound(t, request, strings.Replace(response, `"prompt_tokens":123`, `"prompt_tokens":-5`, 1))
	if invalid.summary.Error == "" || invalid.summary.Tokens.Input.Source != "estimated" || invalid.summary.Tokens.Input.Value != 10 {
		t.Fatal("invalid usage needs a visible error and an explicitly estimated replacement")
	}
}

func TestMultimodalAndBrokenChoicesProducePartialAccounting(t *testing.T) {
	request := `{"model":"gpt-4o-mini","messages":[{"role":"user","content":[{"type":"text","text":"Hello world!"},{"type":"image_url","image_url":{"url":"data:image/png;base64,THIS_IS_NOT_TEXT_TO_TOKENIZE"}}]}]}`
	response := `{"choices":[{"message":{"role":"assistant","content":"Hi"}},{"message":{"content":"broken missing role"}}]}`
	tokens := tokenRound(t, request, response).summary.Tokens
	if tokens.Input.Value != 10 || !tokens.Input.Partial || tokens.Output.Value != 1 || !tokens.Output.Partial {
		t.Fatalf("only visible valid text should be counted: %+v", tokens)
	}
	reported := tokenRound(t, request, `{"choices":[{"message":{"role":"assistant","content":"Hi"}}],"usage":{"prompt_tokens":100,"completion_tokens":2}}`).summary.Tokens
	if !reported.UnpricedInput || reported.UnpricedOutput || reported.Input.Source != "reported" || reported.Input.Value != 100 {
		t.Fatalf("reported media usage is not billable with plain text prices: %+v", reported)
	}
	audio := tokenRound(t, requestJSON(userMessage), `{"choices":[{"message":{"role":"assistant","content":"Hi"}}],"usage":{"prompt_tokens":100,"completion_tokens":20,"completion_tokens_details":{"audio_tokens":10}}}`).summary.Tokens
	if !audio.UnpricedOutput || audio.UnpricedInput || audio.Output.Value != 20 {
		t.Fatal("usage-only media details must also prevent ordinary text pricing")
	}
	cache := tokenRound(t, requestJSON(userMessage), `{"choices":[{"message":{"role":"assistant","content":"Hi"}}],"usage":{"input_tokens":8,"output_tokens":2,"cache_read_input_tokens":50}}`).summary.Tokens
	if !cache.UnpricedInput || !cache.Input.Partial || cache.UnpricedOutput || len(cache.Warnings) == 0 {
		t.Fatal("independent cache contracts must not silently look fully priced")
	}
}

func TestSDKEmptyObjectsDoNotInventTokensOrMedia(t *testing.T) {
	request := `{"model":"gpt-4o-mini","messages":[{"role":"user","content":"Hello world!"}]}`
	response := `{"choices":[{"message":{"role":"assistant","content":"Hi","audio":{"data":"","expires_at":0,"id":"","transcript":""},"function_call":{"arguments":"","name":""},"tool_calls":[],"refusal":"","annotations":null,"vendor_empty":{"zero":0,"nil":null}}}]}`
	estimated := tokenRound(t, request, response).summary.Tokens
	if estimated.Output.Value != 1 || estimated.Output.Partial {
		t.Fatalf("zero-value SDK placeholders must not inflate or invalidate text estimates: %+v", estimated)
	}
	withUsage := strings.TrimSuffix(response, "}") + `,"usage":{"prompt_tokens":10,"completion_tokens":1}}`
	reported := tokenRound(t, request, withUsage).summary.Tokens
	if reported.UnpricedInput || reported.UnpricedOutput || reported.Output.Source != "reported" {
		t.Fatalf("zero-value audio objects are not evidence of actual media: %+v", reported)
	}
}

func TestTokenAccountingBothLogFormatsAndCacheRefresh(t *testing.T) {
	for _, inline := range []bool{false, true} {
		t.Run(map[bool]string{false: "indexed-files", true: "sqlite-json"}[inline], func(t *testing.T) {
			f := newFixture(t, inline)
			request := `{"model":"gpt-4o-mini","messages":[{"role":"user","content":"Hello world!"}]}`
			response := `{"choices":[{"message":{"role":"assistant","content":"Hi"}}]}`
			for _, id := range []int64{1, 3, 5} {
				f.add(t, id, request, response)
			}
			store := fixtureStore(t, f.root)
			overview, err := store.Overview(context.Background(), "session_fixture")
			if err != nil {
				t.Fatal(err)
			}
			var input int64
			for _, round := range overview.Rounds {
				input += round.Tokens.Input.Value
			}
			if input != 30 || overview.Stats.ReportedUsageRounds != 0 {
				t.Fatal("repeated history must be charged on every call, not deduplicated or called reported")
			}
			detail, err := store.Round(context.Background(), "session_fixture", 3)
			if err != nil {
				t.Fatal(err)
			}
			if !reflect.DeepEqual(detail.Round.Tokens, overview.Rounds[1].Tokens) {
				t.Fatalf("overview/detail accounting diverges: %+v vs %+v", detail.Round.Tokens, overview.Rounds[1].Tokens)
			}
			f.add(t, 7, strings.Replace(request, "Hello world!", strings.Repeat("More words ", 20), 1), response)
			refreshed, err := store.Overview(context.Background(), "session_fixture")
			if err != nil || len(refreshed.Rounds) != 4 || refreshed.Rounds[3].Tokens.Input.Value <= 10 {
				t.Fatalf("new requests must refresh estimated accounting: %+v, %v", refreshed, err)
			}
		})
	}
}

func TestTokenEncodingAndRepeatedMessageCounting(t *testing.T) {
	for _, tt := range []struct {
		model string
		name  tokenizer.Encoding
		proxy bool
	}{
		{"gpt-4o-mini", tokenizer.O200kBase, false},
		{"gpt-4.1-mini-2025-04-14", tokenizer.O200kBase, false},
		{"gpt-5-2025-08-07", tokenizer.O200kBase, false},
		{"gpt-4-0613", tokenizer.Cl100kBase, false},
		{"gpt-3.5-turbo", tokenizer.Cl100kBase, false},
		{"qwen3.8-flash", tokenizer.O200kBase, true},
		{"private-gpt-4o", tokenizer.O200kBase, true},
		{"", tokenizer.O200kBase, true},
	} {
		encoding, proxy := tokenEncoding(tt.model)
		if encoding != tt.name || proxy != tt.proxy {
			t.Fatalf("%s: %s, %v", tt.model, encoding, proxy)
		}
	}
	counter, err := make(tokenCounter).encoding(tokenizer.O200kBase)
	if err != nil {
		t.Fatal(err)
	}
	message, err := parseMessage(json.RawMessage(userMessage), 1)
	if err != nil {
		t.Fatal(err)
	}
	first, err := counter.message(message, false)
	if err != nil {
		t.Fatal(err)
	}
	second, err := counter.message(message, false)
	if err != nil || first != second || len(counter.messages) != 1 {
		t.Fatal("cache should avoid repeated BPE work without deduplicating accounting")
	}
}
