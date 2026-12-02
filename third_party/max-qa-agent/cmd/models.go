package main

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"sort"
	"strings"
	"sync"
	"time"

	"agent/core"
)

// defaultModelRefresh 是网关模型清单的默认缓存时间。
// 打开模型菜单时若超过该时间就重新向网关取一次，magpie 增删供应商后无需改配置。
const defaultModelRefresh = 60 * time.Second

// modelCatalog 维护网关实时模型清单。
//
// 旧的实现把 config.module.models 当成唯一白名单，magpie 里加了新供应商
// 必须手改配置再重启。这里改为向网关要 /v1/models：
// config.module.models 仅作为「置顶 + 离线兜底」，其余模型由网关实时提供。
//
// 刷新只发生在 GET /api/models（界面打开模型菜单），读取一律走内存快照，
// 因此不会给会话请求引入任何额外的网关往返延迟。
type modelCatalog struct {
	mu      sync.RWMutex
	config  *core.ModelConfig
	models  []string
	updated time.Time
	lastErr error
	client  *http.Client
}

func newModelCatalog(config *core.ModelConfig) *modelCatalog {
	copied := &core.ModelConfig{}
	if config != nil {
		*copied = *config
		copied.Models = append([]string(nil), config.Models...)
		copied.NonStreamModels = append([]string(nil), config.NonStreamModels...)
		copied.ModelExclude = append([]string(nil), config.ModelExclude...)
	}
	return &modelCatalog{
		config: copied,
		client: &http.Client{Timeout: 8 * time.Second},
	}
}

func (c *modelCatalog) UpdateConfig(config core.ModelConfig) {
	if c == nil {
		return
	}
	copied := config
	copied.Models = append([]string(nil), config.Models...)
	copied.NonStreamModels = append([]string(nil), config.NonStreamModels...)
	copied.ModelExclude = append([]string(nil), config.ModelExclude...)
	c.mu.Lock()
	c.config = &copied
	c.models = nil
	c.updated = time.Time{}
	c.lastErr = nil
	c.mu.Unlock()
}

func (c *modelCatalog) baseUrl() string {
	if c == nil {
		return ""
	}
	c.mu.RLock()
	defer c.mu.RUnlock()
	if c.config == nil {
		return ""
	}
	return strings.TrimRight(strings.TrimSpace(c.config.BaseUrl), "/")
}

func (c *modelCatalog) apiKey() string {
	if c == nil {
		return ""
	}
	c.mu.RLock()
	defer c.mu.RUnlock()
	if c.config == nil {
		return ""
	}
	return c.config.ApiKey
}

func (c *modelCatalog) static() []string {
	if c == nil {
		return nil
	}
	c.mu.RLock()
	defer c.mu.RUnlock()
	if c.config == nil {
		return nil
	}
	return append([]string(nil), c.config.Models...)
}

func (c *modelCatalog) exclude() []string {
	if c == nil {
		return nil
	}
	c.mu.RLock()
	defer c.mu.RUnlock()
	if c.config == nil {
		return nil
	}
	return append([]string(nil), c.config.ModelExclude...)
}

func (c *modelCatalog) refreshInterval() time.Duration {
	if c == nil {
		return defaultModelRefresh
	}
	c.mu.RLock()
	defer c.mu.RUnlock()
	if c.config != nil && c.config.ModelRefreshSeconds > 0 {
		return time.Duration(c.config.ModelRefreshSeconds) * time.Second
	}
	return defaultModelRefresh
}

// List 返回当前模型清单（内存快照），不做任何网络请求。
// 还没同步过网关时返回配置里的静态清单，界面不会空。
func (c *modelCatalog) List(ctx context.Context) []string {
	if c == nil {
		return nil
	}
	c.mu.RLock()
	defer c.mu.RUnlock()
	if len(c.models) == 0 {
		if c.config == nil {
			return nil
		}
		return append([]string{}, c.config.Models...)
	}
	return append([]string{}, c.models...)
}

// Refresh 从网关拉取模型列表并合并静态清单；失败时保留上一份快照。
func (c *modelCatalog) Refresh(ctx context.Context) error {
	baseUrl := c.baseUrl()
	if baseUrl == "" {
		return errors.New("gateway baseUrl is empty")
	}
	request, err := http.NewRequestWithContext(ctx, http.MethodGet, baseUrl+"/models", nil)
	if err != nil {
		return err
	}
	if key := c.apiKey(); key != "" {
		request.Header.Set("Authorization", "Bearer "+key)
	}
	response, err := c.client.Do(request)
	if err != nil {
		c.recordError(err)
		return err
	}
	defer response.Body.Close()
	if response.StatusCode != http.StatusOK {
		err = fmt.Errorf("gateway /models returned HTTP %d", response.StatusCode)
		c.recordError(err)
		return err
	}
	var payload struct {
		Data []struct {
			ID string `json:"id"`
		} `json:"data"`
	}
	if err := json.NewDecoder(response.Body).Decode(&payload); err != nil {
		c.recordError(err)
		return err
	}
	live := make([]string, 0, len(payload.Data))
	seen := make(map[string]bool, len(payload.Data))
	for _, item := range payload.Data {
		id := strings.TrimSpace(item.ID)
		if id == "" || seen[id] || c.excluded(id) {
			continue
		}
		seen[id] = true
		live = append(live, id)
	}
	sort.Strings(live)
	static := c.static()
	merged := make([]string, 0, len(live)+len(static))
	seen = make(map[string]bool, len(live)+len(static))
	for _, id := range static {
		id = strings.TrimSpace(id)
		if id == "" || seen[id] || c.excluded(id) {
			continue
		}
		seen[id] = true
		merged = append(merged, id)
	}
	for _, id := range live {
		if seen[id] {
			continue
		}
		seen[id] = true
		merged = append(merged, id)
	}
	if len(merged) == 0 {
		err = errors.New("gateway returned no models")
		c.recordError(err)
		return err
	}
	c.mu.Lock()
	c.models, c.updated, c.lastErr = merged, time.Now(), nil
	c.mu.Unlock()
	return nil
}

// RefreshIfStale 在清单过期（或从未同步）时同步一次，供界面打开菜单时调用。
func (c *modelCatalog) RefreshIfStale(ctx context.Context) {
	if c.baseUrl() == "" {
		return
	}
	c.mu.RLock()
	fresh := len(c.models) > 0 && time.Since(c.updated) < c.refreshInterval()
	c.mu.RUnlock()
	if fresh {
		return
	}
	_ = c.Refresh(ctx)
}

// Allows 判断模型是否可选：以最近一次同步的清单为准，未同步过则回落静态清单。
func (c *modelCatalog) Allows(model string) bool {
	if c == nil || model == "" {
		return false
	}
	for _, id := range c.List(context.Background()) {
		if id == model {
			return true
		}
	}
	return false
}

// Status 返回上次同步时间和错误，供 /api/models 展示。
func (c *modelCatalog) Status() (time.Time, error) {
	if c == nil {
		return time.Time{}, nil
	}
	c.mu.RLock()
	defer c.mu.RUnlock()
	return c.updated, c.lastErr
}

func (c *modelCatalog) excluded(id string) bool {
	for _, pattern := range c.exclude() {
		pattern = strings.TrimSpace(pattern)
		switch {
		case pattern == "":
			continue
		case strings.HasSuffix(pattern, "*"):
			if strings.HasPrefix(id, strings.TrimSuffix(pattern, "*")) {
				return true
			}
		default:
			if id == pattern {
				return true
			}
		}
	}
	return false
}

func (c *modelCatalog) recordError(err error) {
	c.mu.Lock()
	c.lastErr = err
	c.mu.Unlock()
}
