package core

import (
	"encoding/json"
	"fmt"
	"regexp"
	"sort"
	"strings"
	"sync"
	"time"
)

// 工具族按场景裁剪。
//
// 一个会话下发的工具定义约 106 个、92KB（≈2.7 万 token），实测占单次请求
// 体积的四成。其中 android / web / code 三类能力基本互斥：跑 Android 用例时
// 下发的 playwright 20 个动作、business-code 15 个动作一次都用不到，却要跟着
// 前缀一起每轮重新计费。
//
// 这里按用户输入判断本轮属于哪几类，只下发对应族；判断不出来时退回全量，
// 行为与裁剪前一致。模型发现缺动作时可用 tool_load 动态补回。

// toolFamilyScenes 声明各工具族所属场景；未列出的族视为常驻，任何场景都下发。
var toolFamilyScenes = map[string][]string{
	"android-mcp":       {"android"},
	"app-trace-mcp":     {"android"},
	"playwright":        {"web"},
	"business-code-mcp": {"code"},
	"mind":              {"mind"},
}

type toolSceneRule struct {
	name     string
	keywords []string
}

// 顺序固定，保证同一输入每次得到同样的判定结果。
var toolSceneRules = []toolSceneRule{
	{name: "android", keywords: []string{
		"android", "adb", "apk", "安卓", "设备", "真机", "装机", "安装包",
		"台式机", "gpos", "收银", "点单", "扫码", "小票", "pos机",
	}},
	{name: "web", keywords: []string{
		"http://", "https://", "浏览器", "网页", "h5", "playwright", "web端", "chrome",
	}},
	{name: "code", keywords: []string{
		"代码", "接口", "后端", "分支", "仓库", "源码", "retail", "日志定位", "缺陷定位",
	}},
	{name: "mind", keywords: []string{
		"mind", "需求文档", "prd", "测试分析", "测试计划", "测试用例",
		"文档空间", "项目空间", "知识空间", "docspaceid", "projectid", "resourceid",
	}},
}

// deviceSerialPattern 识别设备序列号（如 DP03261F10437、VA04263J40623）。
// 用户在任务中途往往只把序列号贴回来，这本身就是 Android 真机场景的强信号。
var deviceSerialPattern = regexp.MustCompile(`(?i)\b(dp|va|sq|hs|ts|sm)[0-9][0-9a-z]{8,}`)

// detectToolScenes 从用户输入判定场景集合；为空表示识别不出，按全量处理。
func detectToolScenes(text string) map[string]bool {
	lower := strings.ToLower(text)
	found := map[string]bool{}
	for _, rule := range toolSceneRules {
		for _, keyword := range rule.keywords {
			if strings.Contains(lower, keyword) {
				found[rule.name] = true
				break
			}
		}
	}
	if len(found) == 0 && deviceSerialPattern.MatchString(text) {
		found["android"] = true
	}
	if len(found) == 0 {
		return nil
	}
	return found
}

// resolveToolScenes 结合配置与输入得出本轮场景集；nil 表示全量。
func resolveToolScenes(mode, input string) map[string]bool {
	switch strings.ToLower(strings.TrimSpace(mode)) {
	case "all":
		return nil
	case "", "auto":
		return detectToolScenes(input)
	default:
		scenes := map[string]bool{}
		for _, part := range strings.Split(mode, ",") {
			if part = strings.TrimSpace(strings.ToLower(part)); part != "" {
				scenes[part] = true
			}
		}
		if len(scenes) == 0 {
			return nil
		}
		return scenes
	}
}

// stickyToolScenes 在判不出场景时沿用上一轮的工具集。
//
// 任务中途用户常只回一句「VA04263J40623」「允许」「是测试环境」，这类输入命中不了
// 任何关键词；此刻若退回全量，工具定义会从 68 个跳到 110 个，既多付 40KB，
// 也让整段前缀缓存作废。因此只要不是显式 all 模式，就保持上一轮的选择。
func stickyToolScenes(mode string, current, previous map[string]bool) map[string]bool {
	if len(current) > 0 || len(previous) == 0 {
		return current
	}
	if strings.EqualFold(strings.TrimSpace(mode), "all") {
		return current
	}
	return previous
}

// toolFamilyEnabled 判断某命名空间在给定场景集下是否下发。
func toolFamilyEnabled(nameSpace string, scenes map[string]bool) bool {
	if len(scenes) == 0 {
		return true
	}
	members, listed := toolFamilyScenes[nameSpace]
	if !listed || len(members) == 0 {
		return true
	}
	for _, member := range members {
		if scenes[member] {
			return true
		}
	}
	return false
}

func toolSceneNames(scenes map[string]bool) string {
	if len(scenes) == 0 {
		return "all"
	}
	names := make([]string, 0, len(scenes))
	for name := range scenes {
		names = append(names, name)
	}
	sort.Strings(names)
	return strings.Join(names, ",")
}

func sameToolScenes(a, b map[string]bool) bool {
	if len(a) != len(b) {
		return false
	}
	for name := range a {
		if !b[name] {
			return false
		}
	}
	return true
}

// mergeToolScenes 把本会话手动补发的族并入本轮判定结果；base 为空表示全量。
func mergeToolScenes(base, extra map[string]bool) map[string]bool {
	if len(base) == 0 || len(extra) == 0 {
		return base
	}
	merged := make(map[string]bool, len(base)+len(extra))
	for name := range base {
		merged[name] = true
	}
	for name := range extra {
		merged[name] = true
	}
	return merged
}

// ToolSceneTool 让模型在场景判定不足时按需补回工具族。
type ToolSceneTool struct {
	tm     *ToolManager
	sn     *Snapshot
	mu     sync.Mutex
	scenes map[string]bool
	// OnLoad 在补发成功后回调，让会话把该族记入本会话的额外场景，
	// 避免下一轮重新判定场景时又把它裁掉。
	OnLoad func(family string)
}

func NewToolSceneTool(tm *ToolManager, sn *Snapshot) *ToolSceneTool {
	return &ToolSceneTool{tm: tm, sn: sn}
}

func (t *ToolSceneTool) NameSpace() string { return "tool" }
func (t *ToolSceneTool) Close()            {}

// SetScenes 记录当前生效的场景集，供 tool_load 合并。
func (t *ToolSceneTool) SetScenes(scenes map[string]bool) {
	t.mu.Lock()
	defer t.mu.Unlock()
	t.scenes = scenes
}

func (t *ToolSceneTool) Functions() ([]ToolDescriptor, error) {
	return []ToolDescriptor{{
		Name: "load",
		Description: "补发本轮未下发的工具族。当需要的动作不在当前工具定义里时调用：" +
			"android（android-mcp、app-trace-mcp）、web（playwright）、code（business-code-mcp）、mind（Mind 线上需求文档、测试分析、测试计划与测试用例）。" +
			"成功后这些族的工具从下一轮起可用。只补发定义，不代表获准执行有副作用的操作。",
		InputSchema: map[string]any{
			"type": "object",
			"properties": map[string]any{
				"family": map[string]any{
					"type":        "string",
					"enum":        []any{"android", "web", "code", "mind"},
					"description": "需要补发的工具族",
				},
			},
			"required":             []any{"family"},
			"additionalProperties": false,
		},
	}}, nil
}

func (t *ToolSceneTool) Execute(action, callId, arguments string, timeout time.Duration) (string, error) {
	if action != "load" {
		return "", fmt.Errorf("unknown action: tool_%s", action)
	}
	var request struct {
		Family string `json:"family"`
	}
	if err := json.Unmarshal([]byte(arguments), &request); err != nil {
		return "", fmt.Errorf("解析参数失败：%w", err)
	}
	family := strings.ToLower(strings.TrimSpace(request.Family))
	known := false
	for _, rule := range toolSceneRules {
		if rule.name == family {
			known = true
			break
		}
	}
	if !known {
		return "", fmt.Errorf("未知工具族 %q，可选 android、web、code、mind", request.Family)
	}

	t.mu.Lock()
	defer t.mu.Unlock()
	if len(t.scenes) == 0 {
		return "当前已下发全部工具族，无需补发。", nil
	}
	if t.scenes[family] {
		return fmt.Sprintf("工具族 %s 已在本轮下发范围内。", family), nil
	}
	next := make(map[string]bool, len(t.scenes)+1)
	for name := range t.scenes {
		next[name] = true
	}
	next[family] = true
	t.scenes = next
	t.tm.InstallToolScene(t.sn, next)
	if t.OnLoad != nil {
		t.OnLoad(family)
	}
	return fmt.Sprintf("已补发 %s 工具族，共 %d 个工具定义从下一轮起可用。", family, len(*t.sn.Tool())), nil
}
