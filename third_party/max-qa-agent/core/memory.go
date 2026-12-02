package core

import (
	"database/sql"
	"encoding/json"
	"fmt"
	"strconv"
	"strings"
	"sync"
	"time"

	_ "github.com/glebarez/go-sqlite"
	"github.com/openai/openai-go/v3"
)

type ContextTool struct {
	memories []MemoryItem
	db       *sql.DB
	sn       *Snapshot
	lock     *sync.Mutex
	plugin   *ContextPlugin
}

func (m *ContextTool) Close() {
	if m.db != nil {
		m.db.Close()
	}
}

type MemoryItem struct {
	Id        int64  `json:"id"`
	Content   string `json:"content"`
	UpdatedAt string `json:"updated_at"`
	Removed   bool   `json:"removed"`
}

const CREATE_MEMORY_TABLE = `
CREATE TABLE IF NOT EXISTS memory (
	id INTEGER PRIMARY KEY,
	content TEXT,
	updated_at TEXT,
	removed BOOLEAN,
	messages TEXT
);
`

func NewMemoryTool(fs *Workspace, plugin *ContextPlugin, sn *Snapshot) *ContextTool {
	db, err := sql.Open("sqlite", fs.SessionDir()+"/memory.db")
	if err != nil {
		panic(err)
	}
	_, err = db.Exec(CREATE_MEMORY_TABLE)
	if err != nil {
		panic(err)
	}
	m := &ContextTool{
		memories: []MemoryItem{},
		db:       db,
		sn:       sn,
		lock:     &sync.Mutex{},
		plugin:   plugin,
	}
	err = m.loadMemories()
	if err != nil {
		panic(err)
	}
	return m
}

func (m *ContextTool) loadMemories() error {
	rows, err := m.db.Query("SELECT * FROM memory WHERE removed = false")
	if err != nil {
		return err
	}
	defer rows.Close()
	for rows.Next() {
		var item MemoryItem
		err := rows.Scan(&item.Id, &item.Content, &item.UpdatedAt, &item.Removed, new(string))
		if err != nil {
			return err
		}
		m.memories = append(m.memories, item)
	}
	return nil
}

type AppendMemoryRequest struct {
	Content      string `json:"content"`
	Continuation string `json:"continuation"`
}

type UpdateMemoryRequest struct {
	Id           int64  `json:"id"`
	Content      string `json:"content"`
	Continuation string `json:"continuation"`
}

func (m *ContextTool) readAllMemory(callId, arguments string) (string, error) {
	var memories = make([]map[string]any, 0)
	for _, item := range m.memories {
		if !item.Removed {
			memories = append(memories, map[string]any{
				"id":         item.Id,
				"content":    item.Content,
				"updated_at": item.UpdatedAt,
			})
		}
	}
	jsonBytes, _ := json.Marshal(memories)
	return string(jsonBytes), nil
}

type FilterMemoryRequest struct {
	Filters []string `json:"filters"`
}

func (m *ContextTool) filterMemory(callId, arguments string) (string, error) {
	var req FilterMemoryRequest
	err := json.Unmarshal([]byte(arguments), &req)
	if err != nil {
		return "", err
	}
	var memories = make([]map[string]any, 0)
	for _, item := range m.memories {
		if !item.Removed {
			include := false
			for _, filter := range req.Filters {
				if strings.Contains(item.Content, filter) {
					include = true
					break
				}
			}
			if include {
				memories = append(memories, map[string]any{
					"id":         item.Id,
					"content":    item.Content,
					"updated_at": item.UpdatedAt,
				})
			}
		}
	}
	jsonBytes, _ := json.Marshal(memories)
	return string(jsonBytes), nil
}

type LoadMemoryByIdRequest struct {
	Ids []int64 `json:"ids"`
}

func (m *ContextTool) loadMemoryByIds(callId, arguments string) (string, error) {
	var req LoadMemoryByIdRequest
	err := json.Unmarshal([]byte(arguments), &req)
	if err != nil {
		return "", err
	}
	var memories = make([]map[string]any, 0)
	for _, item := range m.memories {
		if !item.Removed {
			for _, id := range req.Ids {
				if item.Id == id {
					memories = append(memories, map[string]any{
						"id":         item.Id,
						"content":    item.Content,
						"updated_at": item.UpdatedAt,
					})
					break
				}
			}
		}
	}
	jsonBytes, _ := json.Marshal(memories)
	return string(jsonBytes), nil
}

type HandoffRequest struct {
	Continuation string `json:"continuation"`
}

func (m *ContextTool) findParentIndex(callId string) int {
	msessages := m.sn.Message()
	length := len(*msessages)
	parentIndex := -1
	for i := length - 1; i >= 0; i-- {
		message := (*msessages)[i]
		content := message.Message
		role := openai.ChatCompletionMessageParamUnion(content).GetRole()
		if *role == "assistant" {
			if content.OfAssistant.ToolCalls != nil {
				for _, toolCall := range content.OfAssistant.ToolCalls {
					if *toolCall.GetID() == callId {
						parentIndex = i
						return parentIndex
					}
				}
			}
		}
	}
	return parentIndex
}

type Action struct {
	Op      string `json:"op"`
	Id      int    `json:"id"`
	Content string `json:"content"`
}

type MaintainRequest struct {
	Actions      []Action `json:"actions"`
	Continuation string   `json:"continuation"`
}

func (m *ContextTool) check(req MaintainRequest) string {
	errorMsg := make([]string, 0)
	if strings.TrimSpace(req.Continuation) == "" {
		errorMsg = append(errorMsg, "Continuation 不能为空或仅包含空白")
	}

	if req.Actions != nil && len(req.Actions) > 0 {
		availableIDs := make(map[int64]struct{}, len(m.memories))
		deletedBy := make(map[int64]int)
		for _, memory := range m.memories {
			availableIDs[memory.Id] = struct{}{}
		}
		for i, action := range req.Actions {
			if action.Op != "append" && action.Op != "update" && action.Op != "delete" {
				errorMsg = append(errorMsg, "第"+strconv.Itoa(i+1)+"条操作的op类型未知："+action.Op)
			} else if (action.Op == "update" || action.Op == "delete") && action.Id == 0 {
				errorMsg = append(errorMsg, "第"+strconv.Itoa(i+1)+"条操作的id不能为空")
			} else if (action.Op == "append" || action.Op == "update") && action.Content == "" {
				errorMsg = append(errorMsg, "第"+strconv.Itoa(i+1)+"条操作的content不能为空")
			} else if action.Op == "update" || action.Op == "delete" {
				id := int64(action.Id)
				if _, found := availableIDs[id]; !found {
					if deleteIndex, deleted := deletedBy[id]; deleted {
						errorMsg = append(errorMsg, fmt.Sprintf("第%d条操作（op=%s，id=%d）无效：第%d条操作会先删除该记录，此处不能再更新或删除", i+1, action.Op, id, deleteIndex+1))
					} else {
						errorMsg = append(errorMsg, fmt.Sprintf("第%d条操作（op=%s，id=%d）无效：该ID不在当前有效工作记录中，请先调用 context.readAllMemory 确认ID", i+1, action.Op, id))
					}
				} else if action.Op == "delete" {
					delete(availableIDs, id)
					deletedBy[id] = i
				}
			}
		}
	}

	if len(errorMsg) > 0 {
		return "工作记录维护遇到了一些错误：\r\n" + strings.Join(errorMsg, "\n")
	}
	return ""
}

func (m *ContextTool) maintain(callId, arguments string) (string, error) {
	// Implement the logic to maintain
	var req MaintainRequest
	if err := json.Unmarshal([]byte(arguments), &req); err != nil {
		return "参数解析失败，未触发上下文裁剪！", err
	}

	if checkResult := m.check(req); checkResult != "" {
		return checkResult + "\r\n工作记录维护与上下文裁剪未执行！", nil
	}

	for _, action := range req.Actions {
		if "append" == action.Op {
			now := time.Now().Format(time.RFC3339)
			if result, err := m.db.Exec("INSERT INTO memory (content, updated_at, removed, messages) VALUES (?, ?, ?, ?)", action.Content, now, false, ""); err != nil {
				panic(err)
			} else {
				if id, err := result.LastInsertId(); err != nil {
					panic(err)
				} else {
					item := MemoryItem{
						Id:        id,
						Content:   action.Content,
						UpdatedAt: now,
						Removed:   false,
					}
					m.memories = append(m.memories, item)
				}
			}
		} else if "update" == action.Op {
			for index, memory := range m.memories {
				if memory.Id == int64(action.Id) {
					memory.Content = action.Content
					memory.UpdatedAt = time.Now().Format(time.RFC3339)
					if _, err := m.db.Exec("UPDATE memory SET content = ?, updated_at = ? WHERE id = ?", action.Content, time.Now().Format(time.RFC3339), action.Id); err != nil {
						panic(err)
					}
					m.memories[index] = memory

					break
				}
			}

		} else if "delete" == action.Op {
			for index, memory := range m.memories {
				if memory.Id == int64(action.Id) {
					memory.Removed = true
					m.memories[index] = memory
					if _, err := m.db.Exec("UPDATE memory SET removed = ? WHERE id = ?", true, action.Id); err != nil {
						panic(err)
					}
					m.memories = append(m.memories[:index], m.memories[index+1:]...)
					break
				}
			}
		}
	}
	msessages := m.sn.Message()
	offsetStart := 0
	parentIndex := m.findParentIndex(callId)
	if offsetStart != -1 && parentIndex != -1 {
		latestUserIndex := -1
		for i := parentIndex - 1; i >= 0; i-- {
			if (*msessages)[i].Message.OfUser != nil {
				latestUserIndex = i
				break
			}
		}
		for i := offsetStart + 1; i < parentIndex; i++ {
			if i == latestUserIndex {
				continue
			}
			message := (*msessages)[i]
			message.Removed = true
			(*msessages)[i] = message
			m.plugin.Dirty(message)
		}
		m.sn.UpdateMessage(msessages)
		return req.Continuation, nil
	}
	return "", nil
}

func (m *ContextTool) NameSpace() string {
	return "context"
}

func (m *ContextTool) Execute(action, callId, arguments string, timeout time.Duration) (string, error) {
	m.lock.Lock()
	defer m.lock.Unlock()
	if "maintain" == action {
		return m.maintain(callId, arguments)
	} else if "readAllMemory" == action {
		// Handle deleteMemory action
		return m.readAllMemory(callId, arguments)
	} else if "loadMemoryByIds" == action {
		return m.loadMemoryByIds(callId, arguments)
	} else if "filterMemory" == action {
		return m.filterMemory(callId, arguments)
	} else {
		return "", fmt.Errorf("unknown tool call: %s", m.NameSpace()+"."+action)
	}
}

func (m *ContextTool) Functions() ([]ToolDescriptor, error) {
	return []ToolDescriptor{
		{
			Name:        "maintain",
			Description: "批量或单条维护工作记录并裁剪上下文。actions 可省略、为 null 或空数组，表示不修改工作记录，仅执行上下文裁剪；continuation 必填。提供操作时先按顺序校验全部操作，任一操作不合法时整批拒绝，不修改工作记录，也不裁剪执行历史。全部校验通过后按顺序执行操作，成功后裁剪本次调用所在 assistant 消息之前的执行历史，但保留其中最近一条 user 消息，更早的 user 消息仍参与裁剪。原样返回 continuation，不直接返回工作记录。必须单独调用，不与其他工具在同一轮次并行。",
			InputSchema: map[string]any{
				"type": "object",
				"properties": map[string]any{
					"actions": map[string]any{
						"type":        []string{"array", "null"},
						"description": "可选操作数组，按执行顺序排列，一次提交所有仍需保存的变更。已有记录无需修改且足以承接待裁剪历史时，可省略、传 null 或空数组，仅执行上下文裁剪。",
						"items": map[string]any{
							"anyOf": []any{
								map[string]any{
									"type": "object",
									"properties": map[string]any{
										"op": map[string]any{
											"type":        "string",
											"enum":        []string{"append"},
											"description": "向工作记录尾部追加一个条目。",
										},
										"content": map[string]any{
											"type":        "string",
											"description": "待追加的工作记录正文。",
										},
									},
									"required":             []string{"op", "content"},
									"additionalProperties": false,
								},
								map[string]any{
									"type": "object",
									"properties": map[string]any{
										"op": map[string]any{
											"type":        "string",
											"enum":        []string{"update"},
											"description": "以完整正文替换指定工作记录。",
										},
										"id": map[string]any{
											"type":        "integer",
											"description": "待替换的现存工作记录 ID，不能引用本批次已删除的记录；不清楚时先调用 context.readAllMemory。",
										},
										"content": map[string]any{
											"type":        "string",
											"description": "替换后的完整工作记录正文，不是局部补丁。",
										},
									},
									"required":             []string{"op", "id", "content"},
									"additionalProperties": false,
								},
								map[string]any{
									"type": "object",
									"properties": map[string]any{
										"op": map[string]any{
											"type":        "string",
											"enum":        []string{"delete"},
											"description": "删除不再需要的工作记录。",
										},
										"id": map[string]any{
											"type":        "integer",
											"description": "待删除的现存工作记录 ID，不能引用本批次已删除的记录；不清楚时先调用 context.readAllMemory。",
										},
									},
									"required":             []string{"op", "id"},
									"additionalProperties": false,
								},
							},
						},
					},
					"continuation": map[string]any{
						"type":        "string",
						"description": "必填的本次执行交接说明，上下文裁剪后直接可见，不能为空或仅包含空白。应以看不到此前过程消息为前提，写明真实的执行断点和紧接着的具体行动，必要时指出需查阅的工作记录及无需重复的已完成步骤；不能仅填写“读取记录后继续”等固定口令，也不能依赖已裁剪消息中的指代或凭空指定执行阶段。此说明不存入工作记录，后续仍需使用的事实、约束和工作状态应同时保存在工作记录中，不能仅放在这里。",
						"minLength":   1,
					},
				},
				"required":             []string{"continuation"},
				"additionalProperties": false,
			},
			SideEffect: true,
			Strict:     new(bool),
		},
		{
			Name:        "readAllMemory",
			Description: "读取全部工作记录，不触发上下文裁剪。返回 JSON 字符串，内容为条目数组，每个条目包含 id、content 和 RFC3339 格式的 updated_at。",
			InputSchema: map[string]any{
				"type":       "object",
				"properties": map[string]any{},
			},
		},
		{
			Name:        "loadMemoryByIds",
			Description: "按 ID 批量读取工作记录，不触发裁剪。忽略不存在或已删除的 ID，重复 ID 不会产生重复条目；ids 为空数组时返回空数组。返回 JSON 字符串，内容为按工作记录原有顺序排列的条目数组，每个条目包含 id、content 和 RFC3339 格式的 updated_at。",
			InputSchema: map[string]any{
				"type": "object",
				"properties": map[string]any{
					"ids": map[string]any{
						"type":        "array",
						"description": "待读取的工作记录 ID 数组。",
						"items": map[string]any{
							"type": "integer",
						},
					},
				},
				"required":             []string{"ids"},
				"additionalProperties": false,
			},
		},
		{
			Name:        "filterMemory",
			Description: "筛选工作记录，不触发裁剪。正文包含 filters 中的任意一项即符合条件，区分大小写，不使用正则表达式；filters 为空数组或无匹配记录时返回空数组。返回 JSON 字符串，内容为按工作记录原有顺序排列的未删除条目数组，每个条目包含 id、content 和 RFC3339 格式的 updated_at。",
			InputSchema: map[string]any{
				"type": "object",
				"properties": map[string]any{
					"filters": map[string]any{
						"type":        "array",
						"description": "用于匹配正文的子串数组，包含其中任意一个即符合条件，区分大小写。",
						"items": map[string]any{
							"type": "string",
						},
					},
				},
				"required":             []string{"filters"},
				"additionalProperties": false,
			},
		},
	}, nil
}
