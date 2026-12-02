package core

import "time"

type ModelConfig struct {
	ApiKey      string   `json:"apiKey"`
	BaseUrl     string   `json:"baseUrl"`
	Models      []string `json:"models"`
	IsChatModel bool     `json:"isChatModel"`
	// NonStreamModels 列出改走非流式请求的模型（支持 model/* 通配）。
	// 部分供应商在流式转发时不复用前缀缓存，非流式可命中 99% 缓存，流式只有 5%~10%。
	NonStreamModels []string `json:"nonStreamModels,omitempty"`
	ContextMaxBytes int      `json:"contextMaxBytes,omitempty"`
	// ModelRefreshSeconds 是界面模型清单的刷新间隔（秒），默认 60。
	// 模型清单实时取自网关 /v1/models，Models 仅用于置顶和网关不可用时的兜底。
	ModelRefreshSeconds int `json:"modelRefreshSeconds,omitempty"`
	// ModelExclude 列出要从清单隐藏的模型，支持 model/* 前缀通配。
	ModelExclude []string `json:"modelExclude,omitempty"`
}

type LocalMCPConfig struct {
	Name    string   `json:"name"`
	Command string   `json:"command"`
	Args    []string `json:"args"`
}

type RemoteMCPConfig struct {
	URL       string            `json:"url"`
	Transport string            `json:"transport,omitempty"`
	Headers   map[string]string `json:"headers,omitempty"`

	// ConnectTimeout defaults to five minutes.
	ConnectTimeout time.Duration `json:"-"`
}

type Config struct {
	Module              ModelConfig                `json:"module"`
	LocalMcp            map[string]LocalMCPConfig  `json:"localMcp"`
	Dir                 string                     `json:"dir"`
	Env                 map[string]string          `json:"env"`
	Skills              string                     `json:"skills"`
	Knowledge           string                     `json:"knowledge,omitempty"`
	AutoReviewKnowledge bool                       `json:"autoReviewKnowledge,omitempty"`
	ReadOnlyDirs        []string                   `json:"readOnlyDirs,omitempty"`
	RemoteMcp           map[string]RemoteMCPConfig `json:"remoteMcp"`
	// ToolScene 控制工具定义下发范围：auto（默认，按用户输入判定）、
	// all（全量）、或指定场景，如 android / web / code，可用逗号组合。
	ToolScene string `json:"toolScene,omitempty"`
}
