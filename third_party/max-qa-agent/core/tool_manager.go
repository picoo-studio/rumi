package core

import (
	"agent/dev"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"sort"
	"strings"
	"time"

	"github.com/google/jsonschema-go/jsonschema"
)

type ToolManager struct {
	workspace        *Workspace
	tools            map[string]Tool
	ctx              context.Context
	validators       map[string]*jsonschema.Resolved
	schemas          map[string]*jsonschema.Schema
	validationErrors map[string]error
	failures         map[string]int
	executionErr     error
	blockedActions   map[string]error
	blockedAttempts  int
	unknownVariants  map[string]int
	errorSearches    map[string]bool
	audit            *QAStore
}

type ToolDescriptor struct {
	Name        string
	Description string
	InputSchema any
	SideEffect  bool
	Strict      *bool
}

type Tool interface {
	NameSpace() string
	Execute(action, callId, arguments string, timeout time.Duration) (string, error)
	Functions() ([]ToolDescriptor, error)
	Close()
}

type CancelableTool interface {
	ExecuteContext(context.Context, string, string, string, time.Duration) (string, error)
}

type ToolProvider func(tm *ToolManager) Tool

func (tm *ToolManager) Workspace() *Workspace {
	return tm.workspace
}

func newToolManager(workspace *Workspace) *ToolManager {
	tm := &ToolManager{
		workspace:        workspace,
		tools:            make(map[string]Tool),
		ctx:              context.Background(),
		validators:       make(map[string]*jsonschema.Resolved),
		validationErrors: make(map[string]error),
		failures:         make(map[string]int),
	}
	return tm
}

func (tm *ToolManager) Close() {
	for _, tool := range tm.tools {
		tool.Close()
	}
}

func (tm *ToolManager) AddTool(nameSpace string, tool Tool) {
	dev.Log("Adding tool:", nameSpace)
	if _, is := tm.tools[nameSpace]; is {
		panic("Tool already exists: " + nameSpace)
	}
	tm.tools[nameSpace] = tool
}

func (tm *ToolManager) Call(action string, callId, arguments string, timeout time.Duration) (string, error) {
	return tm.CallContext(context.Background(), action, callId, arguments, timeout)
}

func (tm *ToolManager) CallContext(ctx context.Context, action string, callId, arguments string, timeout time.Duration) (result string, err error) {
	if tm.validators == nil {
		tm.validators = make(map[string]*jsonschema.Resolved)
	}
	if tm.validationErrors == nil {
		tm.validationErrors = make(map[string]error)
	}
	if tm.failures == nil {
		tm.failures = make(map[string]int)
	}
	if tm.blockedActions == nil {
		tm.blockedActions = make(map[string]error)
	}
	if tm.executionErr != nil {
		return "", tm.executionErr
	}
	if err := ctx.Err(); err != nil {
		return "", err
	}
	if blocked := tm.blockedActions[action]; blocked != nil {
		tm.blockedAttempts++
		if tm.blockedAttempts >= 3 {
			tm.executionErr = fmt.Errorf("执行已停止：反复调用已隔离工具，触发防循环保护；应保存逐例结果并报告阻塞，不得反复重试。%w", blocked)
			return "", tm.executionErr
		}
		return "", blocked
	}
	defer func() {
		if err == nil {
			delete(tm.failures, action)
			return
		}
		if ctx.Err() != nil {
			return
		}
		tm.failures[action]++
		if tm.failures[action] >= 3 {
			err = fmt.Errorf("工具 %s 在当前用户请求中已隔离：连续失败 3 次，不再发送该工具操作。请保存当前用例的阻塞原因与证据，继续不依赖此工具的用例；无独立项时交付阶段结果，不要在当前请求中再次调用此工具。新的用户消息会重置隔离，可在核实安全后重试；其他工具仍可用。最后错误：%w", action, err)
			tm.blockedActions[action] = err
		}
	}()
	// parts := strings.Split(action, "_")
	// if len(parts) != 2 {
	// 	return "", errors.New("invalid action format")
	// }
	offset := strings.Index(action, "_")
	if offset <= 0 || offset == len(action)-1 {
		err := fmt.Errorf("invalid tool action %q", action)
		if tm.audit != nil {
			if auditErr := tm.audit.RejectReceipt(action, callId, err.Error()); auditErr != nil {
				tm.executionErr = fmt.Errorf("cannot persist rejected call; tool was not sent: %w", auditErr)
				return "", errors.Join(err, tm.executionErr)
			}
		}
		return "", err
	}
	nameSpace := action[:offset]
	functionName := action[offset+1:]
	tool, exists := tm.tools[nameSpace]
	if !exists {
		err := errors.New("tool not found: " + nameSpace)
		if tm.audit != nil {
			if auditErr := tm.audit.RejectReceipt(action, callId, err.Error()); auditErr != nil {
				tm.executionErr = fmt.Errorf("cannot persist rejected call; tool was not sent: %w", auditErr)
				return "", errors.Join(err, tm.executionErr)
			}
		}
		return "", err
	}
	// dev.Log("Calling tool:", nameSpace, "function:", functionName, "callId:", callId, "arguments:", arguments)
	arguments, correctionNotice, validationErr := tm.prepareArguments(action, functionName, arguments, tool)
	if validationErr != nil {
		if tm.audit != nil {
			if auditErr := tm.audit.RejectReceipt(action, callId, validationErr.Error()); auditErr != nil {
				tm.executionErr = fmt.Errorf("cannot persist rejected call; tool was not sent: %w", auditErr)
				return "", errors.Join(validationErr, tm.executionErr)
			}
		}
		return "", validationErr
	}
	if err := ctx.Err(); err != nil {
		return "", err
	}
	var receipt QAReceipt
	if tm.audit != nil && nameSpace != "qa" {
		receipt, err = tm.audit.StartReceipt(action, callId)
		if err != nil {
			tm.executionErr = fmt.Errorf("cannot persist execution receipt; tool was not sent: %w", err)
			return "", tm.executionErr
		}
	}
	if cancelableTool, ok := tool.(CancelableTool); ok {
		result, err = cancelableTool.ExecuteContext(ctx, functionName, callId, arguments, timeout)
	} else {
		result, err = tool.Execute(functionName, callId, arguments, timeout)
	}
	if correctionNotice != "" {
		result = correctionNotice + "\n" + result
	}
	if receipt.ID != "" {
		if auditErr := tm.audit.EndReceipt(receipt, result, err, ctx.Err() != nil ||
			errors.Is(err, context.DeadlineExceeded) || errors.Is(err, context.Canceled)); auditErr != nil {
			tm.executionErr = fmt.Errorf("tool returned but receipt persistence failed; reconcile side effects before any retry: %w", auditErr)
			err = errors.Join(err, tm.executionErr)
		}
	}
	return result, err
}

func (tm *ToolManager) beginTurn() {
	tm.failures = make(map[string]int)
	tm.executionErr = nil
	tm.blockedActions = make(map[string]error)
	tm.blockedAttempts = 0
	tm.unknownVariants = make(map[string]int)
	tm.errorSearches = make(map[string]bool)
	if q, ok := tm.tools["qa"].(*QATool); ok {
		q.reviewed = nil
	}
}

func (tm *ToolManager) prepareArguments(action, functionName, arguments string, tool Tool) (string, string, error) {
	if tm.schemas == nil {
		tm.schemas = make(map[string]*jsonschema.Schema)
	}
	if _, ok := tm.validators[action]; !ok && tm.validationErrors[action] == nil {
		functions, err := tool.Functions()
		if err != nil {
			return "", "", fmt.Errorf("load tool schema %s: %w", action, err)
		}
		found := false
		for _, function := range functions {
			if function.Name != functionName {
				continue
			}
			found = true
			data, err := json.Marshal(function.InputSchema)
			var schema jsonschema.Schema
			if err == nil {
				err = json.Unmarshal(data, &schema)
			}
			var resolved *jsonschema.Resolved
			if err == nil {
				resolved, err = schema.Resolve(nil)
			}
			if err != nil {
				tm.validationErrors[action] = fmt.Errorf("invalid tool schema %s: %w", action, err)
			} else {
				tm.validators[action] = resolved
				tm.schemas[action] = &schema
			}
			break
		}
		if !found {
			var related string
			for _, function := range functions {
				if strings.HasPrefix(functionName, function.Name+"_") && len(function.Name) > len(related) {
					related = function.Name
				}
			}
			if related != "" {
				if tm.unknownVariants == nil {
					tm.unknownVariants = make(map[string]int)
				}
				canonical := strings.TrimSuffix(action, functionName) + related
				tm.unknownVariants[canonical]++
				err := fmt.Errorf("工具 %s 不存在，调用未发送。不要编造占位符或数字后缀；已注册的相关工具是 %s，应先核对其真实 Schema 和当前快照，不能自动替换或执行", action, canonical)
				if tm.unknownVariants[canonical] >= 3 {
					tm.executionErr = fmt.Errorf("执行已停止：反复编造 %s 的工具名，触发防循环保护；未发送这些调用，请报告阻塞并保留台账。%w", canonical, err)
					return "", "", tm.executionErr
				}
				return "", "", err
			}
			return "", "", fmt.Errorf("tool function not found: %s；调用未发送，请使用当前工具定义中的准确名称", action)
		}
	}
	if err := tm.validationErrors[action]; err != nil {
		return "", "", err
	}
	if arguments == "" {
		arguments = "{}"
	}
	var value any
	if err := json.Unmarshal([]byte(arguments), &value); err != nil {
		return "", "", fmt.Errorf("工具 %s 参数不是有效 JSON，调用未发送：%w", action, err)
	}
	if validationErr := tm.validators[action].Validate(value); validationErr != nil {
		schema := tm.schemas[action]
		if object, ok := value.(map[string]any); ok && len(object) > 0 &&
			(action == "android-mcp_list_devices" || action == "knowledge_list") && schema.Ref == "" &&
			len(schema.Properties) == 0 && len(schema.AnyOf) == 0 && len(schema.OneOf) == 0 && len(schema.AllOf) == 0 &&
			tm.validators[action].Validate(map[string]any{}) == nil {
			if action == "knowledge_list" {
				return "{}", "宿主检测到知识项目列表调用包含工具不支持的参数，已忽略这些参数并以空对象查询一次。结果是未筛选的项目目录，不代表已选定项目或检索了项目知识。", nil
			}
			return "{}", "宿主检测到设备列表调用包含工具不支持的参数，已忽略这些参数并以空对象查询一次。结果是未筛选的设备列表，必须核对实际 device_id；不得认为设备或其他条件已被筛选。此调用不会执行设备操作。", nil
		}
		corrections := decodeContainerArguments(value, tm.schemas[action])
		if len(corrections) > 0 && tm.validators[action].Validate(value) == nil {
			encoded, err := json.Marshal(value)
			if err != nil {
				return "", "", fmt.Errorf("encode corrected tool arguments: %w", err)
			}
			return string(encoded), fmt.Sprintf("宿主已按工具 Schema 将参数 %s 的 JSON 字符串解码为容器，并重新校验通过；未重试工具操作。后续请直接传数组/对象，不要再包一层字符串。", strings.Join(corrections, ", ")), nil
		}
		hint := ""
		if schema.Ref == "" && len(schema.AnyOf) == 0 && len(schema.OneOf) == 0 && len(schema.AllOf) == 0 {
			fields := make([]string, 0, len(schema.Properties))
			for field := range schema.Properties {
				fields = append(fields, field)
			}
			sort.Strings(fields)
			hint = fmt.Sprintf("顶层 properties 字段=%v；必填=%v。", fields, schema.Required)
			if len(fields) == 0 {
				hint += "此工具未声明命名参数；不要猜测附加字段，空对象调用使用 {}。"
			}
		}
		return "", "", fmt.Errorf("工具 %s 参数不符合其 JSON Schema，调用未发送。请修正下述字段类型/取值后再调用，不要原样重试。%s仅使用工具声明的属性：%w", action, hint, validationErr)
	}
	return arguments, "", nil
}

func (tm *ToolManager) SetContext(ctx context.Context) {
	tm.ctx = ctx
}

func (tm *ToolManager) Context() context.Context {
	if tm.ctx == nil {
		return context.Background()
	}
	return tm.ctx
}

func (tm *ToolManager) Tools() map[string]Tool {
	return tm.tools
}

func (tm *ToolManager) InstallTool(sn *Snapshot) {
	tm.InstallToolScene(sn, nil)
}

// InstallToolScene 按场景集下发工具定义；scenes 为 nil 表示全量。
//
// 命名空间按名字排序后再注入：工具定义排在请求最前面，顺序一旦变化整个前缀
// 缓存就失效，而 map 遍历顺序每次进程重启都不同，排序可让多次会话复用同一前缀。
func (tm *ToolManager) InstallToolScene(sn *Snapshot, scenes map[string]bool) {
	nameSpaces := make([]string, 0, len(tm.tools))
	for nameSpace := range tm.tools {
		nameSpaces = append(nameSpaces, nameSpace)
	}
	sort.Strings(nameSpaces)
	sn.ResetTools()
	for _, nameSpace := range nameSpaces {
		if !toolFamilyEnabled(nameSpace, scenes) {
			continue
		}
		tool := tm.tools[nameSpace]
		functions, err := tool.Functions()
		if err != nil {
			continue
		}
		for _, function := range functions {
			jsonSchema, err := json.Marshal(function.InputSchema)
			if err != nil {
				continue
			}
			strict := function.SideEffect
			if function.Strict != nil {
				strict = *function.Strict
			}
			toolDefinition := sn.NewToolDefinition(nameSpace+"_"+function.Name, function.Description, jsonSchema, strict)
			sn.AddTool(&toolDefinition)
		}
	}
}
