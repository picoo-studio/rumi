package logviewer

import (
	"context"
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"testing"
)

func TestRoundSearchFullPayloads(t *testing.T) {
	for _, inline := range []bool{false, true} {
		t.Run(fmt.Sprintf("inline=%v", inline), func(t *testing.T) {
			f := newFixture(t, inline)
			content, err := json.Marshal(map[string]string{
				"role": "user", "content": strings.Repeat("context\n", 1200) + "req_ZQX314159_only",
			})
			if err != nil {
				t.Fatal(err)
			}
			f.add(t, 1, requestJSON(string(content)), responseJSON(workMessage, false))
			f.add(t, 2, requestJSON(userMessage), responseJSON(toolCallMessage(t, ToolCall{
				ID: "call", Name: "work.run", Arguments: `{"marker":"arg_ZQX271828_only"}`,
			}), false))
			f.add(t, 3, requestJSON(userMessage), `{"choices":[{"index":0,"message":{"role":"assistant","content":"primary"}},{"index":9,"message":{"role":"assistant","content":"alt_ZQX161803_only"}}]}`)
			f.add(t, 4, `{"model":"test-model","messages":[],"tools":[{"type":"function","function":{"name":"schema","description":"def_ZQX141421_only","parameters":{}}}]}`, responseJSON(workMessage, false))
			f.add(t, 5, requestJSON(userMessage), "{bad_ZQX173205_only")
			f.add(t, 6, requestJSON(`{"role":"user","content":"\u8c03\u7814\u8fb9\u754c"}`), responseJSON(workMessage, false))
			f.add(t, 7, requestJSON(userMessage), responseJSON(`{"role":"assistant","content":"\u8c03\u7814\u8fb9\u754c"}`, false))
			store := fixtureStore(t, f.root)
			for _, tt := range []struct {
				query string
				ids   []int64
			}{
				{"REQ_ZQX314159_ONLY test-model", []int64{1}},
				{"arg_ZQX271828_only", []int64{2}},
				{"alt_ZQX161803_only", []int64{3}},
				{"def_ZQX141421_only", []int64{4}},
				{"bad_ZQX173205_only", []int64{5}},
				{"\u8c03\u7814\u8fb9\u754c", []int64{6, 7}},
				{"\u706b\u7bad", []int64{}},
				{"'; DELETE FROM model_logs; --", []int64{}},
				{" \u3000", []int64{1, 2, 3, 4, 5, 6, 7}},
			} {
				ids, err := store.SearchRounds(context.Background(), "session_fixture", tt.query)
				if err != nil {
					t.Fatal(err)
				}
				if !reflect.DeepEqual(ids, tt.ids) {
					t.Fatalf("search %q = %v; want %v", tt.query, ids, tt.ids)
				}
			}
			overview, err := store.Overview(context.Background(), "session_fixture")
			if err != nil || overview.Stats.Rounds != 7 || len(overview.Rounds) != 7 {
				t.Fatalf("search must not filter the shared overview: %+v, %v", overview, err)
			}
		})
	}
}

func TestRoundSearchRefreshesWithLogs(t *testing.T) {
	for _, inline := range []bool{false, true} {
		t.Run(fmt.Sprintf("inline=%v", inline), func(t *testing.T) {
			f := newFixture(t, inline)
			f.add(t, 1, requestJSON(userMessage), responseJSON(workMessage, false))
			store := fixtureStore(t, f.root)
			query := "\u8c03\u7814\u8fb9\u754c"
			ids, err := store.SearchRounds(context.Background(), "session_fixture", query)
			if err != nil || len(ids) != 0 {
				t.Fatalf("unexpected initial matches: %v, %v", ids, err)
			}
			message, err := json.Marshal(map[string]string{"role": "assistant", "content": query})
			if err != nil {
				t.Fatal(err)
			}
			response := responseJSON(string(message), false)
			f.add(t, 535, requestJSON(userMessage), response)
			ids, err = store.SearchRounds(context.Background(), "session_fixture", query)
			if err != nil || !reflect.DeepEqual(ids, []int64{535}) {
				t.Fatalf("new logs must update the index: %v, %v", ids, err)
			}
			if inline {
				if _, err := f.db.Exec("UPDATE model_logs SET response = ? WHERE id = 1", response); err != nil {
					t.Fatal(err)
				}
			} else if err := os.WriteFile(filepath.Join(f.session, "model", "log_o_1"), []byte(response), 0600); err != nil {
				t.Fatal(err)
			}
			ids, err = store.SearchRounds(context.Background(), "session_fixture", query)
			if err != nil || !reflect.DeepEqual(ids, []int64{1, 535}) {
				t.Fatalf("edited payloads must update the index: %v, %v", ids, err)
			}
		})
	}
}
