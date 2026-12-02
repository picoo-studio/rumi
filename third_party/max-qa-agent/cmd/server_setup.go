package main

import (
	"agent/core"
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"net/url"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"sort"
	"strings"
	"time"
)

const defaultMindMCPURL = "https://mind.maxiot-inc.com/api/mind/tenants/455785b1-1358-45ce-89c0-5a66e56d7826/mcp"
const defaultTodhornAPIBase = "https://api.maxiot.com/v3/max/todhorn/public"

type projectPreset struct {
	ID            string `json:"id"`
	Name          string `json:"name"`
	TenantName    string `json:"tenantName"`
	TenantCode    string `json:"tenantCode"`
	PortfolioCode string `json:"portfolioCode"`
	IssuePrefix   string `json:"issuePrefix"`
	WebURL        string `json:"webUrl"`
	StoreName     string `json:"storeName"`
	DefaultUser   string `json:"defaultUser"`
	PassEnvKey    string `json:"passEnvKey"`
	HasWebPass    bool   `json:"hasWebPass"`
}

var builtInProjectPresets = []projectPreset{
	{
		ID:            "restaurant",
		Name:          "餐饮 · 全球主线",
		TenantName:    "SUNMAX(ASSET)",
		TenantCode:    "TNT2507318t916e5ft3qqqugb8yjjgg9i3",
		PortfolioCode: "POC2603042z9e92z8syxuaz75azv166hif",
		IssuePrefix:   "F38R-*",
		WebURL:        "https://restaurant-web-ng68eh-sc0dev.sandbox.biot-apps.com",
		StoreName:     "test0716 (S002607164480044772)",
		DefaultUser:   "assettest0716@sunmi.com",
		PassEnvKey:    "RESTAURANT_WEB_PASS",
	},
	{
		ID:            "gpos",
		Name:          "泰国 GPOS",
		TenantName:    "Sunmi TH",
		TenantCode:    "TNT221031vlpmjl9c7vmj0afql3d6ri6f9",
		PortfolioCode: "POC250807z54j6ukn9c7rkqmrijtgzlyl0",
		IssuePrefix:   "S02R-*",
		WebURL:        "https://gpos-web--sc1f4g.sandbox.biot-apps.com",
		StoreName:     "teststore0227！ (S002602279025029692)",
		DefaultUser:   "gpostest0227@sunmi.com",
		PassEnvKey:    "GPOS_WEB_PASS",
	},
}

type localCredentials struct {
	TodhornToken string                              `json:"todhornToken,omitempty"`
	Projects     map[string]localProjectCredentials `json:"projects,omitempty"`
}

type localProjectCredentials struct {
	WebPass string `json:"webPass,omitempty"`
}

func (s *sessionServer) credentialsFilePath() string {
	if s.configPath != "" {
		return filepath.Join(filepath.Dir(s.configPath), ".local-credentials.json")
	}
	return filepath.Join(s.config.Dir, ".local-credentials.json")
}

func (s *sessionServer) loadLocalCredentials() localCredentials {
	var creds localCredentials
	if data, err := os.ReadFile(s.credentialsFilePath()); err == nil {
		_ = json.Unmarshal(data, &creds)
	}
	if creds.Projects == nil {
		creds.Projects = map[string]localProjectCredentials{}
	}
	return creds
}

func (s *sessionServer) saveLocalCredentials(creds localCredentials) error {
	data, err := json.MarshalIndent(creds, "", "  ")
	if err != nil {
		return err
	}
	data = append(data, '\n')
	path := s.credentialsFilePath()
	dir := filepath.Dir(path)
	tmp, err := os.CreateTemp(dir, ".cred-*.json.tmp")
	if err != nil {
		return err
	}
	tmpName := tmp.Name()
	cleanup := func() {
		tmp.Close()
		_ = os.Remove(tmpName)
	}
	if err := tmp.Chmod(0600); err != nil {
		cleanup()
		return err
	}
	if _, err := tmp.Write(data); err != nil {
		cleanup()
		return err
	}
	if err := tmp.Close(); err != nil {
		_ = os.Remove(tmpName)
		return err
	}
	return os.Rename(tmpName, path)
}

func (s *sessionServer) projectSessionEnv(projectID string) map[string]string {
	id := strings.TrimSpace(strings.ToLower(projectID))
	if id == "" {
		return nil
	}
	creds := s.loadLocalCredentials()
	projCred := creds.Projects[id]
	pass := strings.TrimSpace(projCred.WebPass)
	if pass == "" {
		return nil
	}
	for _, preset := range builtInProjectPresets {
		if preset.ID == id && preset.PassEnvKey != "" {
			return map[string]string{preset.PassEnvKey: pass}
		}
	}
	return nil
}

type connectedDeviceInfo struct {
	Serial string `json:"serial"`
	Model  string `json:"model"`
}

func listConnectedADBDevices() []connectedDeviceInfo {
	if _, err := exec.LookPath("adb"); err != nil {
		return []connectedDeviceInfo{}
	}
	ctx, cancel := context.WithTimeout(context.Background(), 2*time.Second)
	defer cancel()
	out, err := exec.CommandContext(ctx, "adb", "devices", "-l").Output()
	if err != nil {
		return []connectedDeviceInfo{}
	}
	devices := []connectedDeviceInfo{}
	for _, line := range strings.Split(string(out), "\n") {
		line = strings.TrimSpace(line)
		if line == "" || strings.HasPrefix(line, "List of devices") {
			continue
		}
		fields := strings.Fields(line)
		if len(fields) < 2 || fields[1] != "device" {
			continue
		}
		model := ""
		for _, f := range fields[2:] {
			if strings.HasPrefix(f, "model:") {
				model = strings.TrimPrefix(f, "model:")
				break
			}
		}
		devices = append(devices, connectedDeviceInfo{Serial: fields[0], Model: model})
	}
	return devices
}

const defaultBootstrapConfigJSON = `{
  "module": {
    "apiKey": "REPLACE_WITH_YOUR_API_KEY",
    "baseUrl": "https://api.openai.com/v1",
    "models": ["REPLACE_WITH_YOUR_MODEL"],
    "isChatModel": true
  },
  "localMcp": {
    "android-mcp": {
      "name": "android-mcp",
      "command": "./tools/android-mcp/android-mcp",
      "args": ["-output-dir", "${SESSION_DIR}"]
    }
  },
  "remoteMcp": {
    "mind": {
      "url": "` + defaultMindMCPURL + `",
      "transport": "streamable-http",
      "headers": {
        "Authorization": "Bearer REPLACE_WITH_YOUR_MIND_TOKEN"
      }
    }
  },
  "dir": "./data",
  "env": {},
  "skills": "./skills",
  "knowledge": "./knowledge"
}
`

func isPlaceholderValue(value string) bool {
	trimmed := strings.TrimSpace(value)
	return trimmed == "" || strings.Contains(trimmed, "REPLACE_WITH_")
}

func configuredModels(models []string) []string {
	out := make([]string, 0, len(models))
	seen := make(map[string]bool, len(models))
	for _, m := range models {
		trimmed := strings.TrimSpace(m)
		if isPlaceholderValue(trimmed) || seen[trimmed] {
			continue
		}
		seen[trimmed] = true
		out = append(out, trimmed)
	}
	return out
}

func configNeedsSetup(cfg core.Config) bool {
	if strings.TrimSpace(cfg.Module.BaseUrl) == "" {
		return true
	}
	if strings.Contains(cfg.Module.ApiKey, "REPLACE_WITH_") {
		return true
	}
	return len(configuredModels(cfg.Module.Models)) == 0
}

func normalizeBearerToken(raw string) string {
	trimmed := strings.TrimSpace(raw)
	if trimmed == "" {
		return ""
	}
	if strings.HasPrefix(trimmed, "Bearer ") {
		token := strings.TrimSpace(strings.TrimPrefix(trimmed, "Bearer "))
		if token == "" {
			return ""
		}
		return "Bearer " + token
	}
	if strings.HasPrefix(strings.ToLower(trimmed), "bearer ") {
		token := strings.TrimSpace(trimmed[len("bearer "):])
		if token == "" {
			return ""
		}
		return "Bearer " + token
	}
	return "Bearer " + trimmed
}

func validateHTTPBaseURL(raw string) (string, error) {
	trimmed := strings.TrimRight(strings.TrimSpace(raw), "/")
	if trimmed == "" {
		return "", errors.New("请填写模型网关地址（Base URL）")
	}
	parsed, err := url.Parse(trimmed)
	if err != nil || (parsed.Scheme != "http" && parsed.Scheme != "https") || parsed.Hostname() == "" || parsed.Fragment != "" {
		return "", errors.New("模型网关地址必须是完整的 http:// 或 https:// URL")
	}
	return trimmed, nil
}

type setupStateResponse struct {
	NeedsSetup          bool                  `json:"needsSetup"`
	ConfigPath          string                `json:"configPath,omitempty"`
	RepoRoot            string                `json:"repoRoot"`
	Platform            setupPlatformInfo     `json:"platform"`
	Checks              setupEnvironment      `json:"checks"`
	Devices             []connectedDeviceInfo `json:"devices"`
	Module              setupModuleState      `json:"module"`
	Tools               setupToolsState       `json:"tools"`
	Mind                setupMindState        `json:"mind"`
	Todhorn             setupTodhornState     `json:"todhorn"`
	Projects            []projectPreset       `json:"projects"`
	AutoReviewKnowledge bool                  `json:"autoReviewKnowledge"`
}

type setupTodhornState struct {
	HasToken bool `json:"hasToken"`
}

type setupPlatformInfo struct {
	OS   string `json:"os"`
	Arch string `json:"arch"`
}

type setupEnvironment struct {
	AdbInstalled       bool `json:"adbInstalled"`
	NpxInstalled       bool `json:"npxInstalled"`
	AndroidBinaryReady bool `json:"androidBinaryReady"`
	AppTraceSupported  bool `json:"appTraceSupported"`
}

type setupModuleState struct {
	BaseUrl     string   `json:"baseUrl"`
	HasApiKey   bool     `json:"hasApiKey"`
	Models      []string `json:"models"`
	IsChatModel bool     `json:"isChatModel"`
}

type setupToolsState struct {
	AndroidMcp  bool `json:"androidMcp"`
	Playwright  bool `json:"playwright"`
	AppTraceMcp bool `json:"appTraceMcp"`
}

type setupMindState struct {
	Enabled    bool   `json:"enabled"`
	URL        string `json:"url"`
	HasToken   bool   `json:"hasToken"`
	DefaultURL string `json:"defaultUrl"`
}

func (s *sessionServer) repoRootDir() string {
	if s.configPath != "" {
		return filepath.Dir(s.configPath)
	}
	if wd, err := os.Getwd(); err == nil {
		return wd
	}
	return "."
}

func (s *sessionServer) buildSetupState() setupStateResponse {
	cfg := s.currentConfig()
	root := s.repoRootDir()

	npxBin := "npx"
	if runtime.GOOS == "windows" {
		npxBin = "npx.cmd"
	}
	_, adbErr := exec.LookPath("adb")
	_, npxErr := exec.LookPath(npxBin)

	genericAndroid := filepath.Join(root, "tools", "android-mcp", "android-mcp")
	resolvedAndroid := core.ResolveMCPCommand(genericAndroid, runtime.GOOS, runtime.GOARCH)
	androidReady := false
	if info, err := os.Stat(resolvedAndroid); err == nil && !info.IsDir() {
		androidReady = true
	}

	mindCfg, hasMind := cfg.RemoteMcp["mind"]
	mindURL := strings.TrimSpace(mindCfg.URL)
	if mindURL == "" {
		mindURL = defaultMindMCPURL
	}
	mindHasToken := hasMind && !core.HasUnconfiguredRemoteMCPPlaceholder(mindCfg) &&
		!isPlaceholderValue(mindCfg.Headers["Authorization"])

	_, hasAndroid := cfg.LocalMcp["android-mcp"]
	_, hasPlaywright := cfg.LocalMcp["playwright"]
	_, hasAppTrace := cfg.LocalMcp["app-trace-mcp"]

	creds := s.loadLocalCredentials()
	projects := make([]projectPreset, len(builtInProjectPresets))
	for i, preset := range builtInProjectPresets {
		preset.HasWebPass = strings.TrimSpace(creds.Projects[preset.ID].WebPass) != ""
		projects[i] = preset
	}

	return setupStateResponse{
		NeedsSetup: configNeedsSetup(cfg),
		ConfigPath: s.configPath,
		RepoRoot:   filepath.ToSlash(root),
		Platform: setupPlatformInfo{
			OS:   runtime.GOOS,
			Arch: runtime.GOARCH,
		},
		Checks: setupEnvironment{
			AdbInstalled:       adbErr == nil,
			NpxInstalled:       npxErr == nil,
			AndroidBinaryReady: androidReady,
			AppTraceSupported:  runtime.GOOS == "darwin" && runtime.GOARCH == "arm64",
		},
		Devices: listConnectedADBDevices(),
		Module: setupModuleState{
			BaseUrl:     cfg.Module.BaseUrl,
			HasApiKey:   !isPlaceholderValue(cfg.Module.ApiKey),
			Models:      configuredModels(cfg.Module.Models),
			IsChatModel: cfg.Module.IsChatModel,
		},
		Tools: setupToolsState{
			AndroidMcp:  hasAndroid,
			Playwright:  hasPlaywright,
			AppTraceMcp: hasAppTrace,
		},
		Mind: setupMindState{
			Enabled:    mindHasToken,
			URL:        mindURL,
			HasToken:   mindHasToken,
			DefaultURL: defaultMindMCPURL,
		},
		Todhorn: setupTodhornState{
			HasToken: strings.TrimSpace(creds.TodhornToken) != "",
		},
		Projects:            projects,
		AutoReviewKnowledge: cfg.AutoReviewKnowledge,
	}
}

func (s *sessionServer) getSetup(w http.ResponseWriter, r *http.Request) {
	w.Header().Set("Cache-Control", "no-store")
	apiJSON(w, http.StatusOK, s.buildSetupState())
}

func (s *sessionServer) probeSetupModels(w http.ResponseWriter, r *http.Request) {
	var request struct {
		BaseUrl string `json:"baseUrl"`
		ApiKey  string `json:"apiKey"`
	}
	if !decodeBody(w, r, &request) {
		return
	}
	baseURL, err := validateHTTPBaseURL(request.BaseUrl)
	if err != nil {
		apiError(w, http.StatusBadRequest, err.Error())
		return
	}
	apiKey := strings.TrimSpace(request.ApiKey)
	if apiKey == "" {
		existing := s.currentConfig().Module.ApiKey
		if !isPlaceholderValue(existing) {
			apiKey = existing
		}
	}

	ctx, cancel := context.WithTimeout(r.Context(), 8*time.Second)
	defer cancel()
	httpReq, err := http.NewRequestWithContext(ctx, http.MethodGet, baseURL+"/models", nil)
	if err != nil {
		apiError(w, http.StatusBadRequest, err.Error())
		return
	}
	if apiKey != "" {
		httpReq.Header.Set("Authorization", "Bearer "+apiKey)
	}
	client := &http.Client{Timeout: 8 * time.Second}
	resp, err := client.Do(httpReq)
	if err != nil {
		apiError(w, http.StatusBadGateway, "无法连接模型网关："+err.Error())
		return
	}
	defer resp.Body.Close()
	if resp.StatusCode != http.StatusOK {
		apiError(w, http.StatusBadGateway, fmt.Sprintf("模型网关 /models 返回 HTTP %d，请检查网关地址与 API Key", resp.StatusCode))
		return
	}
	var payload struct {
		Data []struct {
			ID string `json:"id"`
		} `json:"data"`
	}
	if err := json.NewDecoder(resp.Body).Decode(&payload); err != nil {
		apiError(w, http.StatusBadGateway, "解析模型网关响应失败："+err.Error())
		return
	}
	models := make([]string, 0, len(payload.Data))
	seen := make(map[string]bool, len(payload.Data))
	for _, item := range payload.Data {
		id := strings.TrimSpace(item.ID)
		if id == "" || seen[id] {
			continue
		}
		seen[id] = true
		models = append(models, id)
	}
	sort.Strings(models)
	if len(models) == 0 {
		apiError(w, http.StatusBadGateway, "模型网关未返回可用模型，请手动输入模型 ID")
		return
	}
	apiJSON(w, http.StatusOK, map[string]any{"models": models})
}

func (s *sessionServer) testSetupMind(w http.ResponseWriter, r *http.Request) {
	var request struct {
		URL   string `json:"url"`
		Token string `json:"token"`
	}
	if !decodeBody(w, r, &request) {
		return
	}
	mindURL := strings.TrimSpace(request.URL)
	if mindURL == "" {
		mindURL = defaultMindMCPURL
	}
	parsed, err := url.Parse(mindURL)
	if err != nil || (parsed.Scheme != "http" && parsed.Scheme != "https") || parsed.Hostname() == "" || parsed.Fragment != "" {
		apiError(w, http.StatusBadRequest, "Mind Endpoint 必须是完整的 http:// 或 https:// URL")
		return
	}
	auth := normalizeBearerToken(request.Token)
	if auth == "" {
		existing := s.currentConfig().RemoteMcp["mind"]
		if !core.HasUnconfiguredRemoteMCPPlaceholder(existing) && !isPlaceholderValue(existing.Headers["Authorization"]) {
			auth = existing.Headers["Authorization"]
		}
	}
	if auth == "" {
		apiError(w, http.StatusBadRequest, "请先填写 Mind 个人访问令牌（ut_...）")
		return
	}

	count, err := core.ProbeRemoteMCP("mind", core.RemoteMCPConfig{
		URL:            mindURL,
		Transport:      "streamable-http",
		Headers:        map[string]string{"Authorization": auth},
		ConnectTimeout: 10 * time.Second,
	})
	if err != nil {
		apiError(w, http.StatusBadGateway, "Mind MCP 连接校验失败（请核对 ut_ 令牌与网络）："+err.Error())
		return
	}
	apiJSON(w, http.StatusOK, map[string]any{
		"ok":        true,
		"toolCount": count,
		"message":   fmt.Sprintf("Mind 连接成功，已就绪 %d 个文档与知识工具", count),
	})
}

func (s *sessionServer) testSetupTodhorn(w http.ResponseWriter, r *http.Request) {
	var request struct {
		Token   string `json:"token"`
		BaseURL string `json:"baseUrl,omitempty"`
	}
	if !decodeBody(w, r, &request) {
		return
	}
	token := strings.TrimSpace(request.Token)
	token = strings.TrimPrefix(token, "Bearer ")
	token = strings.TrimPrefix(token, "bearer ")
	token = strings.TrimSpace(token)
	if token == "" {
		token = strings.TrimSpace(s.loadLocalCredentials().TodhornToken)
	}
	if token == "" {
		apiError(w, http.StatusBadRequest, "请先粘贴腾黄个人 Token（X-Token）")
		return
	}

	apiBase := strings.TrimRight(strings.TrimSpace(request.BaseURL), "/")
	if apiBase == "" {
		apiBase = defaultTodhornAPIBase
	}
	preset := builtInProjectPresets[0]
	payload, _ := json.Marshal(map[string]any{
		"request": map[string]any{
			"portfolioCode": preset.PortfolioCode,
			"pageNum":       1,
			"pageSize":      1,
		},
		"context": map[string]any{
			"tenantCode": preset.TenantCode,
		},
	})
	ctx, cancel := context.WithTimeout(r.Context(), 10*time.Second)
	defer cancel()
	httpReq, err := http.NewRequestWithContext(ctx, http.MethodPost, apiBase+"/IssueQueryFacade/pageIssues", bytes.NewReader(payload))
	if err != nil {
		apiError(w, http.StatusBadRequest, err.Error())
		return
	}
	httpReq.Header.Set("Content-Type", "application/json")
	httpReq.Header.Set("X-Token", token)
	client := &http.Client{Timeout: 10 * time.Second}
	resp, err := client.Do(httpReq)
	if err != nil {
		apiError(w, http.StatusBadGateway, "连接腾黄接口失败："+err.Error())
		return
	}
	defer resp.Body.Close()
	if resp.StatusCode != http.StatusOK {
		apiError(w, http.StatusBadGateway, fmt.Sprintf("腾黄接口返回 HTTP %d，请检查 Token 是否过期", resp.StatusCode))
		return
	}
	var envelope struct {
		Success bool   `json:"success"`
		Msg     string `json:"msg"`
		Data    struct {
			Total int `json:"total"`
		} `json:"data"`
	}
	if err := json.NewDecoder(resp.Body).Decode(&envelope); err != nil {
		apiError(w, http.StatusBadGateway, "解析腾黄响应失败："+err.Error())
		return
	}
	if !envelope.Success {
		msg := envelope.Msg
		if msg == "" {
			msg = "鉴权未通过或无该租户权限"
		}
		apiError(w, http.StatusBadGateway, "腾黄 Token 校验未通过："+msg)
		return
	}
	apiJSON(w, http.StatusOK, map[string]any{
		"ok":      true,
		"message": fmt.Sprintf("腾黄连接成功！已验证可读 %s 缺陷库（共 %d 条记录）", preset.Name, envelope.Data.Total),
	})
}

type saveSetupRequest struct {
	Module struct {
		BaseUrl     string   `json:"baseUrl"`
		ApiKey      string   `json:"apiKey"`
		Models      []string `json:"models"`
		IsChatModel bool     `json:"isChatModel"`
	} `json:"module"`
	Tools struct {
		AndroidMcp  bool `json:"androidMcp"`
		Playwright  bool `json:"playwright"`
		AppTraceMcp bool `json:"appTraceMcp"`
	} `json:"tools"`
	Mind struct {
		Enabled bool   `json:"enabled"`
		URL     string `json:"url"`
		Token   string `json:"token"`
	} `json:"mind"`
	Todhorn struct {
		Token      string `json:"token"`
		ClearToken bool   `json:"clearToken,omitempty"`
	} `json:"todhorn"`
	ProjectPasswords    map[string]string `json:"projectPasswords,omitempty"`
	AutoReviewKnowledge bool              `json:"autoReviewKnowledge"`
}

func defaultPlaywrightMCPConfig() core.LocalMCPConfig {
	cmd := "npx"
	if runtime.GOOS == "windows" {
		cmd = "npx.cmd"
	}
	return core.LocalMCPConfig{
		Name:    "playwright",
		Command: cmd,
		Args: []string{
			"--yes",
			"@playwright/mcp@0.0.86",
			"--browser",
			"chrome",
			"--isolated",
			"--image-responses",
			"omit",
			"--output-dir",
			"${SESSION_USER_DIR}/browser-artifacts",
		},
	}
}

func (s *sessionServer) loadEditableRawConfig() core.Config {
	if s.configPath != "" {
		if data, err := os.ReadFile(s.configPath); err == nil {
			var raw core.Config
			if json.Unmarshal(data, &raw) == nil {
				return raw
			}
		}
	}
	return s.currentConfig()
}

func writeConfigAtomically(path string, cfg core.Config) error {
	data, err := json.MarshalIndent(cfg, "", "  ")
	if err != nil {
		return err
	}
	data = append(data, '\n')
	dir := filepath.Dir(path)
	tmp, err := os.CreateTemp(dir, ".config-*.json.tmp")
	if err != nil {
		return err
	}
	tmpName := tmp.Name()
	cleanup := func() {
		tmp.Close()
		_ = os.Remove(tmpName)
	}
	if err := tmp.Chmod(0600); err != nil {
		cleanup()
		return err
	}
	if _, err := tmp.Write(data); err != nil {
		cleanup()
		return err
	}
	if err := tmp.Close(); err != nil {
		_ = os.Remove(tmpName)
		return err
	}
	return os.Rename(tmpName, path)
}

func (s *sessionServer) saveSetup(w http.ResponseWriter, r *http.Request) {
	var req saveSetupRequest
	if !decodeBody(w, r, &req) {
		return
	}
	baseURL, err := validateHTTPBaseURL(req.Module.BaseUrl)
	if err != nil {
		apiError(w, http.StatusBadRequest, err.Error())
		return
	}
	models := configuredModels(req.Module.Models)
	if len(models) == 0 {
		apiError(w, http.StatusBadRequest, "请至少填写或探测选择一个默认模型 ID")
		return
	}

	existing := s.currentConfig()
	raw := s.loadEditableRawConfig()

	raw.Module.BaseUrl = baseURL
	raw.Module.Models = models
	raw.Module.IsChatModel = req.Module.IsChatModel
	if trimmedKey := strings.TrimSpace(req.Module.ApiKey); trimmedKey != "" {
		if strings.Contains(trimmedKey, "REPLACE_WITH_") {
			apiError(w, http.StatusBadRequest, "请填写有效的 API Key（若本地网关无需鉴权可留空）")
			return
		}
		raw.Module.ApiKey = trimmedKey
	} else if !isPlaceholderValue(existing.Module.ApiKey) {
		raw.Module.ApiKey = existing.Module.ApiKey
	} else {
		raw.Module.ApiKey = ""
	}

	if strings.TrimSpace(raw.Dir) == "" {
		raw.Dir = "./data"
	}
	if raw.Env == nil {
		raw.Env = map[string]string{}
	}
	if strings.TrimSpace(raw.ToolScene) == "" {
		raw.ToolScene = "auto"
	}
	if raw.LocalMcp == nil {
		raw.LocalMcp = map[string]core.LocalMCPConfig{}
	}
	if raw.RemoteMcp == nil {
		raw.RemoteMcp = map[string]core.RemoteMCPConfig{}
	}

	if req.Tools.AndroidMcp {
		if _, ok := raw.LocalMcp["android-mcp"]; !ok {
			raw.LocalMcp["android-mcp"] = core.LocalMCPConfig{
				Name:    "android-mcp",
				Command: "./tools/android-mcp/android-mcp",
				Args:    []string{"-output-dir", "${SESSION_DIR}"},
			}
		}
	} else {
		delete(raw.LocalMcp, "android-mcp")
	}

	if req.Tools.Playwright {
		if _, ok := raw.LocalMcp["playwright"]; !ok {
			raw.LocalMcp["playwright"] = defaultPlaywrightMCPConfig()
		}
	} else {
		delete(raw.LocalMcp, "playwright")
	}

	if req.Tools.AppTraceMcp {
		if _, ok := raw.LocalMcp["app-trace-mcp"]; !ok {
			raw.LocalMcp["app-trace-mcp"] = core.LocalMCPConfig{
				Name:    "app-trace-mcp",
				Command: "./tools/app-trace-mcp/app-trace-mcp",
				Args:    []string{"${SESSION_DIR}"},
			}
		}
	} else {
		delete(raw.LocalMcp, "app-trace-mcp")
	}

	if req.Mind.Enabled {
		mindURL := strings.TrimSpace(req.Mind.URL)
		if mindURL == "" {
			mindURL = defaultMindMCPURL
		}
		parsed, err := url.Parse(mindURL)
		if err != nil || (parsed.Scheme != "http" && parsed.Scheme != "https") || parsed.Hostname() == "" || parsed.Fragment != "" {
			apiError(w, http.StatusBadRequest, "Mind Endpoint 必须是完整的 http:// 或 https:// URL")
			return
		}
		auth := normalizeBearerToken(req.Mind.Token)
		if strings.Contains(auth, "REPLACE_WITH_") {
			apiError(w, http.StatusBadRequest, "请粘贴真实的 Mind 个人访问令牌（ut_...）")
			return
		}
		if auth == "" {
			prevMind := existing.RemoteMcp["mind"]
			if !core.HasUnconfiguredRemoteMCPPlaceholder(prevMind) && !isPlaceholderValue(prevMind.Headers["Authorization"]) {
				auth = prevMind.Headers["Authorization"]
			}
		}
		if auth == "" {
			apiError(w, http.StatusBadRequest, "启用 Mind MCP 时请填写个人访问令牌（ut_...），或先关闭 Mind 开关")
			return
		}
		raw.RemoteMcp["mind"] = core.RemoteMCPConfig{
			URL:       mindURL,
			Transport: "streamable-http",
			Headers:   map[string]string{"Authorization": auth},
		}
	} else {
		delete(raw.RemoteMcp, "mind")
	}

	if req.AutoReviewKnowledge && strings.TrimSpace(raw.Knowledge) == "" && existing.Knowledge == "" {
		apiError(w, http.StatusBadRequest, "开启自动经验评审需启用共享知识目录（knowledge）")
		return
	}
	raw.AutoReviewKnowledge = req.AutoReviewKnowledge

	creds := s.loadLocalCredentials()
	if req.Todhorn.ClearToken {
		creds.TodhornToken = ""
	} else if tok := strings.TrimSpace(req.Todhorn.Token); tok != "" {
		tok = strings.TrimSpace(strings.TrimPrefix(strings.TrimPrefix(tok, "Bearer "), "bearer "))
		if strings.Contains(tok, "REPLACE_WITH_") {
			apiError(w, http.StatusBadRequest, "请粘贴真实的腾黄个人 Token")
			return
		}
		creds.TodhornToken = tok
	}
	for id, pass := range req.ProjectPasswords {
		id = strings.TrimSpace(strings.ToLower(id))
		trimmedPass := strings.TrimSpace(pass)
		if trimmedPass == "" {
			continue
		}
		creds.Projects[id] = localProjectCredentials{WebPass: trimmedPass}
	}
	if creds.TodhornToken != "" || len(creds.Projects) > 0 {
		if err := s.saveLocalCredentials(creds); err != nil {
			apiError(w, http.StatusInternalServerError, "保存本地凭据失败："+err.Error())
			return
		}
	} else if req.Todhorn.ClearToken {
		_ = os.Remove(s.credentialsFilePath())
	}

	var resolved core.Config
	if s.configPath != "" {
		if err := writeConfigAtomically(s.configPath, raw); err != nil {
			apiError(w, http.StatusInternalServerError, "写入配置文件失败："+err.Error())
			return
		}
		loaded, err := loadConfig(s.configPath)
		if err != nil {
			apiError(w, http.StatusBadRequest, "配置校验未通过："+err.Error())
			return
		}
		loaded.Dir = existing.Dir
		resolved = loaded
	} else {
		resolved = cloneConfig(raw)
		resolved.Dir = existing.Dir
		if resolved.Skills == "" {
			resolved.Skills = existing.Skills
		}
		if resolved.Knowledge == "" {
			resolved.Knowledge = existing.Knowledge
		}
	}

	s.mu.Lock()
	s.config = resolved
	s.catalog.UpdateConfig(resolved.Module)
	s.mu.Unlock()

	go func() {
		ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		defer cancel()
		_ = s.catalog.Refresh(ctx)
	}()

	apiJSON(w, http.StatusOK, s.buildSetupState())
}
