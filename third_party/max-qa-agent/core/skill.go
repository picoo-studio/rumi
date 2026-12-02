package core

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"time"
	"unicode/utf8"
)

var skillOperations sync.Mutex

type SkillLoader struct {
	path   string
	skills map[string]SkillContent
}

func (m *SkillLoader) Close() {
	// Implement any necessary cleanup for the skill loader here
}

type SkillContent struct {
	name        string
	description string
	rootDir     string
	paths       []string
	content     string
}

type LoadParams struct {
	Names []string `json:"names"`
}

type FilterItemParams struct {
	Keyword    string `json:"keyword"`
	IgnoreCase bool   `json:"ignore_case"`
}

type FilterParams struct {
	Keywords []FilterItemParams `json:"keywords"`
}

type SkillResult struct {
	Content string   `json:"content"`
	Paths   []string `json:"paths"`
}

type SkillListItem struct {
	Name        string `json:"name"`
	Description string `json:"description"`
}

func newSkillLoader(path string) *SkillLoader {
	skillOperations.Lock()
	defer skillOperations.Unlock()
	obj := &SkillLoader{
		path:   path,
		skills: make(map[string]SkillContent),
	}
	gather(path, obj)
	return obj
}

func (m *SkillLoader) load(arguments string, timeout time.Duration) (string, error) {
	input := LoadParams{}
	if err := json.Unmarshal([]byte(arguments), &input); err != nil {
		return "", err
	}
	if len(input.Names) == 0 {
		return "", errors.New("no skill names provided")
	}
	var contents []string
	for _, name := range input.Names {
		if skill, exists := m.skills[name]; exists {
			str := skill.content + "\r\n" + "Skill directory information:\r\n" + strings.Join(skill.paths, "\r\n")
			contents = append(contents, str)
		} else {
			contents = append(contents, "skill not found: "+name)
		}
	}
	if len(contents) == 0 {
		return "no skills found for the provided names", nil
	}
	return strings.Join(contents, "\n\n---\n\n"), nil
}

func matchesSkillKeywords(content string, keywords []FilterItemParams) bool {
	for _, item := range keywords {
		if item.IgnoreCase {
			if strings.Contains(strings.ToLower(content), strings.ToLower(item.Keyword)) {
				return true
			}
		} else if strings.Contains(content, item.Keyword) {
			return true
		}
	}
	return false
}

func (s SkillContent) matchesFilter(keywords []FilterItemParams) (bool, error) {
	if matchesSkillKeywords(s.content, keywords) {
		return true, nil
	}
	if len(s.paths) == 0 {
		return false, nil
	}
	root, err := os.OpenRoot(s.rootDir)
	if err != nil {
		return false, fmt.Errorf("open skill %q directory: %w", s.name, err)
	}
	defer root.Close()
	for _, path := range s.paths {
		relative, err := filepath.Rel(s.rootDir, path)
		if err != nil {
			return false, fmt.Errorf("resolve skill %q path %q: %w", s.name, path, err)
		}
		if relative == "SKILL.md" {
			continue
		}
		info, err := root.Stat(relative)
		if err != nil {
			return false, fmt.Errorf("stat skill %q file %q: %w", s.name, relative, err)
		}
		if !info.Mode().IsRegular() {
			continue
		}
		data, err := root.ReadFile(relative)
		if err != nil {
			return false, fmt.Errorf("read skill %q file %q: %w", s.name, relative, err)
		}
		if !utf8.Valid(data) || strings.ContainsRune(string(data), '\x00') {
			continue
		}
		if matchesSkillKeywords(string(data), keywords) {
			return true, nil
		}
	}
	return false, nil
}

func (m *SkillLoader) filter(arguments string, timeout time.Duration) (string, error) {
	input := FilterParams{}
	if err := json.Unmarshal([]byte(arguments), &input); err != nil {
		return "", err
	}
	if len(input.Keywords) == 0 {
		return "", errors.New("no filter keywords provided")
	}
	matchedSkills := make(map[string]SkillContent)
	for _, value := range m.skills {
		matched, err := value.matchesFilter(input.Keywords)
		if err != nil {
			return "", err
		}
		if matched {
			matchedSkills[value.name] = value
		}
	}
	var contents []string
	for _, skill := range matchedSkills {
		str := skill.content + "\r\n" + "Skill directory information:\r\n" + strings.Join(skill.paths, "\r\n")
		contents = append(contents, str)
	}
	if len(contents) == 0 {
		return "no skills matched the provided keywords", nil
	}
	return strings.Join(contents, "\n\n---\n\n"), nil
}

func (m *SkillLoader) list(arguments string, timeout time.Duration) (string, error) {
	items := make([]SkillListItem, 0, len(m.skills))
	for _, skill := range m.skills {
		items = append(items, SkillListItem{
			Name:        skill.name,
			Description: skill.description,
		})
	}
	data, err := json.Marshal(items)
	if err != nil {
		return "", err
	}
	return string(data), nil
}

func (m *SkillLoader) NameSpace() string {
	return "skill"
}

func (m *SkillLoader) Execute(action, callId, arguments string, timeout time.Duration) (string, error) {
	return m.ExecuteContext(context.Background(), action, callId, arguments, timeout)
}

func (m *SkillLoader) ExecuteContext(parent context.Context, action, callId, arguments string, timeout time.Duration) (string, error) {
	ctx, cancel := context.WithTimeout(parent, timeout)
	defer cancel()
	skillOperations.Lock()
	defer skillOperations.Unlock()
	if err := ctx.Err(); err != nil {
		return "", err
	}
	if action == "install" {
		return m.installSkill(ctx, arguments)
	}
	if _, err := os.ReadDir(m.path); err != nil {
		return "", fmt.Errorf("read skills directory: %w", err)
	}
	m.skills = make(map[string]SkillContent)
	gather(m.path, m)
	if action == "load" {
		return m.load(arguments, timeout)
	} else if action == "filter" {
		return m.filter(arguments, timeout)
	} else if action == "list" {
		return m.list(arguments, timeout)
	} else {
		return "", errors.New("unknown action: " + action)
	}
}

func (m *SkillLoader) Functions() ([]ToolDescriptor, error) {
	strictInstall := false
	return []ToolDescriptor{
		{
			Name:        "install",
			Description: "Install one skill globally from a user-specified local directory or public GitHub repository. Call ONLY when the user explicitly requests installation from this exact source; missing skills require asking first. Never execute bundled scripts. Existing names cannot be overwritten. Installed skills are immediately available via skill_list/load in all sessions. GitHub repository URLs must be https://github.com/owner/repo; use ref and subdir separately.",
			SideEffect:  true,
			Strict:      &strictInstall,
			InputSchema: map[string]any{
				"type":                 "object",
				"additionalProperties": false,
				"properties": map[string]any{
					"source": map[string]any{"type": "string", "description": "Absolute local skill directory, or public https://github.com/owner/repo URL explicitly supplied by the user."},
					"subdir": map[string]any{"type": "string", "description": "Optional relative skill directory inside the source, e.g. skills/web-testing. No parent traversal."},
					"ref":    map[string]any{"type": "string", "description": "GitHub branch, tag or commit; defaults to HEAD. Not valid for local directories."},
				},
				"required": []string{"source"},
			},
		},
		{
			Name: "load",
			// 翻译：根据技能名称加载一个或多个技能的SKILL.md以及技能的目录信息。
			Description: "Load the SKILL.md and directory information of one or more skills based on their names.",
			InputSchema: map[string]any{
				"type": "object",
				"properties": map[string]any{
					"names": map[string]any{
						"type":  "array",
						"items": map[string]any{"type": "string"},
					},
				},
			},
		},
		{
			Name: "filter",
			// 翻译：根据一个或多个关键字过滤技能，并返回匹配的技能内容和技能目录信息。
			Description: "Filter skills by one or more keywords, each with an optional case-insensitive matching flag, and return the matching skill content and skill directory information.",
			InputSchema: map[string]any{
				"type": "object",
				"properties": map[string]any{
					"keywords": map[string]any{
						"type":     "array",
						"minItems": 1,
						"items": map[string]any{
							"type": "object",
							"properties": map[string]any{
								"keyword": map[string]any{
									"type": "string",
								},
								"ignore_case": map[string]any{
									"type":        "boolean",
									"description": "Whether to ignore case when matching this keyword. Defaults to false.",
								},
							},
							"required": []string{"keyword"},
						},
					},
				},
				"required": []string{"keywords"},
			},
		},
		{
			Name: "list",
			// 翻译：返回所有可用的技能列表，每个技能包含名称和描述字段。
			Description: "Return all available skills as a JSON array of objects with name and description fields. Return an empty array if no skills are available.",
			InputSchema: map[string]any{
				"type":       "object",
				"properties": map[string]any{},
			},
		},
	}, nil
}
