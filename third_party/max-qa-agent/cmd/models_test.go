package main

import (
	"context"
	"net/http"
	"net/http/httptest"
	"reflect"
	"sync/atomic"
	"testing"

	"agent/core"
)

func TestModelCatalogFollowsGateway(t *testing.T) {
	var calls atomic.Int32
	ids := atomic.Value{}
	ids.Store([]string{"workbuddy/deepseek", "qwen/x"})
	gateway := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path != "/models" {
			t.Errorf("unexpected path %s", r.URL.Path)
		}
		if r.Header.Get("Authorization") != "Bearer key" {
			t.Errorf("missing bearer header: %q", r.Header.Get("Authorization"))
		}
		calls.Add(1)
		w.Header().Set("Content-Type", "application/json")
		payload := `{"data":[`
		for index, id := range ids.Load().([]string) {
			if index > 0 {
				payload += ","
			}
			payload += `{"id":"` + id + `"}`
		}
		payload += `]}`
		_, _ = w.Write([]byte(payload))
	}))
	defer gateway.Close()

	catalog := newModelCatalog(&core.ModelConfig{
		BaseUrl: gateway.URL, ApiKey: "key", Models: []string{"maxiot/default"},
	})
	_ = catalog.Refresh(context.Background())
	got := catalog.List(context.Background())
	want := []string{"maxiot/default", "qwen/x", "workbuddy/deepseek"}
	if !reflect.DeepEqual(got, want) {
		t.Fatalf("list = %v, want %v", got, want)
	}

	// 网关新增模型后，同一个 catalog 能跟上（前提是刷新间隔已过）。
	ids.Store([]string{"workbuddy/deepseek", "new/model"})
	catalog.mu.Lock()
	catalog.updated = catalog.updated.Add(-2 * catalog.refreshInterval())
	catalog.mu.Unlock()
	catalog.RefreshIfStale(context.Background())
	got = catalog.List(context.Background())
	want = []string{"maxiot/default", "new/model", "workbuddy/deepseek"}
	if !reflect.DeepEqual(got, want) {
		t.Fatalf("after refresh list = %v, want %v", got, want)
	}
	if !catalog.Allows("new/model") || catalog.Allows("removed/model") {
		t.Fatalf("Allows did not follow refreshed list")
	}
	if calls.Load() < 2 {
		t.Fatalf("expected gateway to be queried again, calls = %d", calls.Load())
	}
}

func TestModelCatalogCachesWithinRefreshWindow(t *testing.T) {
	var calls atomic.Int32
	gateway := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		calls.Add(1)
		_, _ = w.Write([]byte(`{"data":[{"id":"a/b"}]}`))
	}))
	defer gateway.Close()
	catalog := newModelCatalog(&core.ModelConfig{BaseUrl: gateway.URL})
	_ = catalog.Refresh(context.Background())
	for i := 0; i < 5; i++ {
		if models := catalog.List(context.Background()); len(models) != 1 {
			t.Fatalf("unexpected models %v", models)
		}
	}
	if calls.Load() != 1 {
		t.Fatalf("gateway called %d times, want 1", calls.Load())
	}
}

func TestModelCatalogFallsBackWhenGatewayDown(t *testing.T) {
	gateway := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.WriteHeader(http.StatusInternalServerError)
	}))
	gateway.Close()

	catalog := newModelCatalog(&core.ModelConfig{BaseUrl: gateway.URL, Models: []string{"static/one"}})
	_ = catalog.Refresh(context.Background())
	got := catalog.List(context.Background())
	if !reflect.DeepEqual(got, []string{"static/one"}) {
		t.Fatalf("fallback list = %v", got)
	}
	if _, err := catalog.Status(); err == nil {
		t.Fatal("expected error to be recorded")
	}
	if !catalog.Allows("static/one") || catalog.Allows("other/model") {
		t.Fatal("fallback whitelist should only allow configured models")
	}
}

func TestModelCatalogExcludePatterns(t *testing.T) {
	gateway := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		_, _ = w.Write([]byte(`{"data":[{"id":"cline/a"},{"id":"cline/b"},{"id":"keep/c"},{"id":"exact/d"}]}`))
	}))
	defer gateway.Close()
	catalog := newModelCatalog(&core.ModelConfig{
		BaseUrl: gateway.URL, ModelExclude: []string{"cline/*", "exact/d"},
	})
	_ = catalog.Refresh(context.Background())
	got := catalog.List(context.Background())
	if !reflect.DeepEqual(got, []string{"keep/c"}) {
		t.Fatalf("exclude list = %v", got)
	}
}

func TestModelCatalogRefreshInterval(t *testing.T) {
	catalog := newModelCatalog(&core.ModelConfig{ModelRefreshSeconds: 15})
	if catalog.refreshInterval().Seconds() != 15 {
		t.Fatalf("refresh = %v, want 15s", catalog.refreshInterval())
	}
	if def := newModelCatalog(&core.ModelConfig{}); def.refreshInterval() != defaultModelRefresh {
		t.Fatalf("default refresh = %v", def.refreshInterval())
	}
}
