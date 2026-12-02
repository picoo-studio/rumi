package core

import (
	"context"
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

func liveKnowledgeConfig(t *testing.T) Config {
	t.Helper()
	path := os.Getenv("MAX_QA_LIVE_KNOWLEDGE_CONFIG")
	if path == "" {
		t.Skip("set MAX_QA_LIVE_KNOWLEDGE_CONFIG to explicitly enable a real model API check")
	}
	data, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	var config Config
	if err := json.Unmarshal(data, &config); err != nil {
		t.Fatal(err)
	}
	if config.Knowledge == "" || len(config.Module.Models) == 0 {
		t.Fatal("live check requires configured project knowledge and model")
	}
	if !filepath.IsAbs(config.Knowledge) {
		config.Knowledge = filepath.Join(filepath.Dir(path), config.Knowledge)
	}
	config.LocalMcp = nil
	config.RemoteMcp = nil
	config.Skills = t.TempDir()
	return config
}

func TestLiveKnowledgeFreshAndRestored(t *testing.T) {
	config := liveKnowledgeConfig(t)
	hook := func(tm *ToolManager, _ *PluginManager) {
		for name, tool := range tm.tools {
			if name != "knowledge" {
				tool.Close()
				delete(tm.tools, name)
			}
		}
	}
	dir := t.TempDir()
	posts := []string{
		"仅验证 xinwu 餐饮项目知识读取，不操作设备，不写文件。检索快照 snapshot 的版本与适用范围。" +
			"只返回一个JSON对象，不要代码围栏；字段为 source、sha256、finding。" +
			"source是读取到的文件名，sha256逐字引用该文件的哈希，finding简述适用边界。不把经验当新授权。",
		"继续核验快照 snapshot 知识，仍只返回 source、sha256、finding JSON 对象，引用本轮读到的实际文件和哈希。",
	}
	for i, input := range posts {
		var session *Session
		if i == 0 {
			session = NewSession(dir, config, hook, nil)
		} else {
			session = ResumeSession(dir, config, hook, nil)
		}
		ctx, cancel := context.WithTimeout(context.Background(), 90*time.Second)
		response, err := session.PostContext(ctx, input, config.Module.Models[0], nil)
		cancel()
		if err != nil {
			session.Close()
			t.Fatalf("live knowledge turn %d: %v", i+1, err)
		}
		var answer struct {
			Source  string `json:"source"`
			SHA256  string `json:"sha256"`
			Finding string `json:"finding"`
		}
		if err := json.Unmarshal([]byte(response.Choices[0].Message.Content), &answer); err != nil {
			session.Close()
			t.Fatalf("live model did not return the requested evidence shape: %v", err)
		}
		if !knowledgeName(answer.Source) || !strings.HasSuffix(answer.Source, ".md") || answer.Finding == "" {
			session.Close()
			t.Fatal("live model returned missing or invalid source/finding")
		}
		output, err := session.knowledge.Execute("read", "verify", `{"project":"xinwu-restaurant","file":"`+answer.Source+`","offset":1}`, time.Second)
		session.Close()
		if err != nil {
			t.Fatal(err)
		}
		var source knowledgeExcerpt
		if err := json.Unmarshal([]byte(output), &source); err != nil {
			t.Fatal(err)
		}
		if len(answer.SHA256) != 64 || answer.SHA256 != source.SHA256 {
			t.Fatal("live model cited a hash that does not match the actual knowledge file")
		}
		t.Logf("turn %d: real model cited %s with matching SHA256; only read-only knowledge tools were available", i+1, answer.Source)
	}
}
