package logviewer

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"net/http/httptest"
	"net/url"
	"path/filepath"
	"reflect"
	"strings"
	"testing"
)

func TestFullHistoryPaginationAndFiltering(t *testing.T) {
	f := newFixture(t, true)
	f.add(t, 1, requestJSON(developerMessage), responseJSON(workMessage, false))
	db := testDB(t, filepath.Join(f.session, "context.db"))
	if _, err := db.Exec("CREATE TABLE history (id INTEGER, timestamp INTEGER, role TEXT, removed BOOLEAN, message TEXT)"); err != nil {
		t.Fatal(err)
	}
	for _, row := range []struct {
		id      int
		role    string
		removed bool
		raw     string
	}{
		{1, "developer", false, developerMessage},
		{4, "user", true, `{"role":"user","content":"needle","name":"person","vendor":{"zero":0}}`},
		{10, "assistant", false, `{"role":"assistant","content":"answer","reasoning_content":"recorded"}`},
		{15, "tool", true, "{"},
	} {
		if _, err := db.Exec("INSERT INTO history VALUES (?, ?, ?, ?, ?)", row.id, 1792740000, row.role, row.removed, row.raw); err != nil {
			t.Fatal(err)
		}
	}
	store := fixtureStore(t, f.root)
	first, err := store.History(context.Background(), "session_fixture", HistoryQuery{Limit: 2, State: "all"})
	if err != nil {
		t.Fatal(err)
	}
	if first.Total != 4 || len(first.Entries) != 2 || first.Entries[0].ID != 15 ||
		first.Entries[0].Error == "" || first.Entries[0].Raw != "{" ||
		first.Entries[1].ID != 10 || first.Entries[1].Message == nil {
		t.Fatalf("malformed rows must remain visible and pagination must use history IDs: %+v", first)
	}
	second, err := store.History(context.Background(), "session_fixture", HistoryQuery{Offset: 2, Limit: 2, State: "all"})
	if err != nil || second.Total != 4 || second.Entries[0].ID != 4 || second.Entries[1].ID != 1 {
		t.Fatalf("incorrect second page: %+v, %v", second, err)
	}
	for _, tt := range []struct {
		state  string
		search string
		total  int
	}{
		{"active", "", 2}, {"removed", "", 2}, {"all", "NEEDLE", 1},
		{"all", "reasoning_content", 1}, {"all", "'; DELETE FROM history; --", 0},
	} {
		page, err := store.History(context.Background(), "session_fixture", HistoryQuery{Limit: 100, State: tt.state, Search: tt.search})
		if err != nil || page.Total != tt.total {
			t.Fatalf("filter %+v = %+v, %v", tt, page, err)
		}
	}
	handler, err := NewHandler(f.root)
	if err != nil {
		t.Fatal(err)
	}
	for _, tt := range []struct {
		query  string
		status int
	}{
		{"", 200}, {"?state=removed&limit=1&offset=1", 200},
		{"?limit=201", 400}, {"?limit=0", 400}, {"?limit=bad", 400},
		{"?offset=-1", 400}, {"?offset=bad", 400}, {"?state=invalid", 400},
		{"?role=user", 200}, {"?role=other", 200}, {"?role=invalid", 400},
	} {
		recorder := httptest.NewRecorder()
		handler.ServeHTTP(recorder, httptest.NewRequest("GET", "/api/sessions/session_fixture/history"+tt.query, nil))
		if recorder.Code != tt.status || !json.Valid(recorder.Body.Bytes()) {
			t.Fatalf("history%s: HTTP %d, %s", tt.query, recorder.Code, recorder.Body.String())
		}
		if recorder.Header().Get("Cache-Control") != "no-store" {
			t.Fatal("history contains private messages and must not be cached")
		}
	}
}

func TestFuzzyMatching(t *testing.T) {
	for _, tt := range []struct {
		value string
		query string
		want  bool
	}{
		{"context.maintain", "CTXMNT", true},
		{"context.maintain", "maintaincontext", false},
		{"MCP read_file retry", "retry MCP", true},
		{"MCP read_file retry", "retry missing", false},
		{"abc", "ac", true},
		{"abc", "ca", false},
		{"abc", "aa", false},
		{"anything", " \t\n\u0085\u3000", true},
		{"context.maintain 42", "\u00a0CTXMNT\u300042", true},
		{"a.b", "a.b", true},
		{"axb", "a.b", false},
		{"100%", "%", true},
		{"100", "%", false},
		{"\u4e0a\u4e0b\u6587\u88c1\u526a", "\u4e0a\u4e0b\u88c1\u526a", true},
		{"\u4e0a\u4e0b\u6587\u88c1\u526a", "\u526a\u88c1", false},
		{"x\U0001f680y\U0001f680", "\U0001f680\U0001f680", true},
		{"x\U0001f680y", "\U0001f680\U0001f680", false},
		{"\ufeffvalue", "\ufeff", true},
		{"value", "\ufeff", false},
	} {
		t.Run(tt.query+"/"+tt.value, func(t *testing.T) {
			if got := fuzzyMatches(tt.value, strings.Fields(strings.ToLower(tt.query))); got != tt.want {
				t.Fatalf("fuzzyMatches(%q, %q) = %v; want %v", tt.value, tt.query, got, tt.want)
			}
		})
	}
}

func TestHistoryFuzzyRoleFilteringBeforePagination(t *testing.T) {
	f := newFixture(t, true)
	f.add(t, 1, requestJSON(developerMessage), responseJSON(workMessage, false))
	db := testDB(t, filepath.Join(f.session, "context.db"))
	if _, err := db.Exec("CREATE TABLE history (id INTEGER, timestamp INTEGER, role TEXT, removed BOOLEAN, message TEXT)"); err != nil {
		t.Fatal(err)
	}
	roles := []string{"developer", "system", "user", "assistant", "tool", "custom", ""}
	for id := 1; id <= 140; id++ {
		role := roles[(id-1)%len(roles)]
		raw := fmt.Sprintf(`{"role":%q,"content":"context.maintain alpha beta"}`, role)
		if id == 134 {
			raw = "{broken needle"
		}
		if _, err := db.Exec("INSERT INTO history VALUES (?, ?, ?, ?, ?)", id, 1792740000, role, id%2 == 0, raw); err != nil {
			t.Fatal(err)
		}
	}
	store := fixtureStore(t, f.root)
	for _, tt := range []struct {
		name  string
		query HistoryQuery
		total int
		ids   []int64
	}{
		{"role before pagination", HistoryQuery{Limit: 3, Offset: 1, State: "all", Role: "tool"}, 20, []int64{131, 124, 117}},
		{"combined search state role", HistoryQuery{Limit: 3, Offset: 1, State: "removed", Role: "tool", Search: "BETA CTXMNT"}, 10, []int64{124, 110, 96}},
		{"all matches beyond first page", HistoryQuery{Limit: 2, Offset: 18, State: "all", Role: "user", Search: "CTXMNT"}, 20, []int64{10, 3}},
		{"empty result array", HistoryQuery{Limit: 2, Offset: 100, State: "all", Role: "user", Search: "CTXMNT"}, 20, []int64{}},
		{"all standard roles", HistoryQuery{Limit: 2, State: "active", Role: "assistant"}, 10, []int64{137, 123}},
		{"system role", HistoryQuery{Limit: 2, State: "all", Role: "system"}, 20, []int64{135, 128}},
		{"developer role", HistoryQuery{Limit: 2, State: "all", Role: "developer"}, 20, []int64{134, 127}},
		{"custom and missing roles", HistoryQuery{Limit: 4, State: "all", Role: "other"}, 40, []int64{140, 139, 133, 132}},
		{"malformed record remains searchable", HistoryQuery{Limit: 5, State: "all", Role: "developer", Search: "broken needle"}, 1, []int64{134}},
		{"history id", HistoryQuery{Limit: 5, State: "all", Search: "134"}, 1, []int64{134}},
		{"blank query", HistoryQuery{Limit: 2, State: "all", Search: " \u0085\u3000"}, 140, []int64{140, 139}},
		{"literal wildcard", HistoryQuery{Limit: 5, State: "all", Search: "%"}, 0, []int64{}},
		{"literal SQL", HistoryQuery{Limit: 5, State: "all", Search: "' OR 1=1 --"}, 0, []int64{}},
	} {
		t.Run(tt.name, func(t *testing.T) {
			page, err := store.History(context.Background(), "session_fixture", tt.query)
			if err != nil {
				t.Fatal(err)
			}
			ids := make([]int64, 0, len(page.Entries))
			for _, entry := range page.Entries {
				ids = append(ids, entry.ID)
			}
			if page.Total != tt.total || !reflect.DeepEqual(ids, tt.ids) || page.Entries == nil {
				t.Fatalf("got total %d, IDs %v; want total %d, IDs %v", page.Total, ids, tt.total, tt.ids)
			}
			if tt.name == "malformed record remains searchable" && (page.Entries[0].Error == "" || page.Entries[0].Raw != "{broken needle") {
				t.Fatal("search must preserve malformed messages and their parse errors")
			}
		})
	}
	if _, err := store.History(context.Background(), "session_fixture", HistoryQuery{Limit: 1, State: "all", Role: "' OR 1=1 --"}); !errors.Is(err, ErrInvalidQuery) {
		t.Fatalf("invalid role must be explicitly rejected: %v", err)
	}
	handler, err := NewHandler(f.root)
	if err != nil {
		t.Fatal(err)
	}
	values := url.Values{"q": {"BETA CTXMNT"}, "role": {"tool"}, "state": {"removed"}, "limit": {"3"}, "offset": {"1"}}
	recorder := httptest.NewRecorder()
	handler.ServeHTTP(recorder, httptest.NewRequest("GET", "/api/sessions/session_fixture/history?"+values.Encode(), nil))
	var page HistoryPage
	if err := json.Unmarshal(recorder.Body.Bytes(), &page); err != nil {
		t.Fatal(err)
	}
	if recorder.Code != 200 || page.Total != 10 || len(page.Entries) != 3 || page.Entries[0].ID != 124 || page.Offset != 1 || page.Limit != 3 {
		t.Fatalf("HTTP filters must reach the store: %d %s", recorder.Code, recorder.Body.String())
	}
}

func TestMissingHistoryIsExplicit(t *testing.T) {
	f := newFixture(t, true)
	handler, err := NewHandler(f.root)
	if err != nil {
		t.Fatal(err)
	}
	recorder := httptest.NewRecorder()
	handler.ServeHTTP(recorder, httptest.NewRequest("GET", "/api/sessions/session_fixture/history", nil))
	if recorder.Code != 404 {
		t.Fatalf("missing history must not look like successful empty data: %d %s", recorder.Code, recorder.Body.String())
	}
}
