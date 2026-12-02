package main

import (
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"
	"time"
)

func TestGUIBrowserFixture(t *testing.T) {
	if os.Getenv("AGENT_GUI_BROWSER_TEST") != "1" {
		t.Skip("set AGENT_GUI_BROWSER_TEST=1 for the bounded local browser fixture")
	}
	var userDir string
	var mu sync.Mutex
	calls := []string{}
	model := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		data, err := io.ReadAll(r.Body)
		if err != nil {
			t.Error(err)
			return
		}
		var request struct {
			Model    string `json:"model"`
			Messages []struct {
				Role    string `json:"role"`
				Content any    `json:"content"`
			} `json:"messages"`
		}
		if err := json.Unmarshal(data, &request); err != nil {
			t.Error(err)
			return
		}
		mu.Lock()
		calls = append(calls, request.Model)
		mu.Unlock()
		last := fmt.Sprint(request.Messages[len(request.Messages)-1].Content)
		if strings.Contains(last, "触发错误") {
			w.WriteHeader(400)
			fmt.Fprintln(w, `{"error":{"message":"local fixture error"}}`)
			return
		}
		if strings.Contains(last, "等待排队") {
			select {
			case <-time.After(8 * time.Second):
			case <-r.Context().Done():
				return
			}
		}
		w.Header().Set("Content-Type", "text/event-stream")
		for _, chunk := range []string{"已收到你的请求。", " **工作空间已更新**，请查看生成结果。"} {
			data, err := json.Marshal(map[string]any{
				"id": "browser-reply", "object": "chat.completion.chunk", "created": 1, "model": request.Model,
				"choices": []any{map[string]any{"index": 0, "delta": map[string]string{"role": "assistant", "content": chunk}}},
			})
			if err != nil {
				t.Error(err)
				return
			}
			fmt.Fprintf(w, "data: %s\n\n", data)
			w.(http.Flusher).Flush()
			time.Sleep(time.Second)
		}
		if err := os.WriteFile(filepath.Join(userDir, "生成结果.md"), []byte("# 已完成\n\n这是本地浏览器联调产生的真实文件。\n"), 0600); err != nil {
			t.Error(err)
		}
		fmt.Fprintf(w, "data: {\"id\":\"browser-reply\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":%q,\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n", request.Model)
		fmt.Fprintln(w, "data: [DONE]")
		fmt.Fprintln(w)
	}))
	defer model.Close()
	s := testServer(t, model.URL+"/v1")
	s.config.Module.Models = []string{"test-model", "alternate-model"}
	s.config.Module.IsChatModel = true
	id := createTestSession(t, s)
	userDir = filepath.Join(s.sessions[id].dir, "user")
	if err := os.Mkdir(filepath.Join(userDir, "src"), 0700); err != nil {
		t.Fatal(err)
	}
	for path, content := range map[string]string{
		"README.md":    "# GUI 联调项目\n\n这是 **真实文件内容**。\n",
		"src/main.go":  "package main\n\nfunc main() {}\n",
		"index.html":   `<html><head><link rel="stylesheet" href="style.css"></head><body><h1>真实 HTML 预览</h1><script>parent.document.title="unsafe"</script></body></html>`,
		"style.css":    "h1 {color: rgb(145, 105, 245)}",
		"untrusted.md": `<img src=x onerror=alert(1)><script>alert(1)</script>`,
	} {
		if err := os.WriteFile(filepath.Join(userDir, path), []byte(content), 0600); err != nil {
			t.Fatal(err)
		}
	}
	done := make(chan struct{})
	var once sync.Once
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path == "/__gui_test/calls" && r.Method == "GET" {
			mu.Lock()
			defer mu.Unlock()
			apiJSON(w, http.StatusOK, calls)
			return
		}
		if r.URL.Path == "/__gui_test/close" && r.Method == "POST" {
			once.Do(func() { close(done) })
			w.WriteHeader(http.StatusNoContent)
			return
		}
		s.ServeHTTP(w, r)
	}))
	defer server.Close()
	fmt.Printf("GUI_BROWSER_URL=%s\n", server.URL)
	fmt.Printf("GUI_BROWSER_USER_DIR=%s\n", userDir)
	fmt.Printf("GUI_BROWSER_WORKSPACE=%s/workspace?session=%s\n", server.URL, id)
	select {
	case <-done:
	case <-time.After(5 * time.Minute):
		t.Fatal("interactive browser validation timed out")
	case <-t.Context().Done():
	}
}
