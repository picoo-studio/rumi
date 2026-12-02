package core

import (
	"agent/dev"
	"context"
	"database/sql"
	"errors"
	"fmt"
	"strings"
	"sync"
	"time"

	"github.com/openai/openai-go/v3"
)

type Session struct {
	contextData   *Snapshot
	pluginManager *PluginManager
	toolManager   *ToolManager
	modelClient   *ModelClient
	contextPlugin *ContextPlugin
	lock          sync.Mutex
	workspace     *Workspace
	knowledge     *KnowledgeTool
	qa            *QAStore
	toolSceneMode string
	toolScenes    map[string]bool
	extraScenes   map[string]bool
	sceneTool     *ToolSceneTool
}

func (session *Session) Workspace() *Workspace {
	return session.workspace
}

func (session *Session) QA() *QAStore { return session.qa }

func (session *Session) HistoryMessage() []MessageEntry {
	return session.contextPlugin.HistoryMessage()
}

func (session *Session) before(msg MessageEntry) {
	plugins := session.pluginManager.Plugins()
	for _, plugin := range plugins {
		plugin.OnMessage(session.contextData, msg)
	}
}

func (session *Session) after(ctx context.Context, modelName string, _streaming Streaming, msg *ModelResponse) (*ModelResponse, error) {
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	plugins := session.pluginManager.Plugins()

	if msg == nil {
		return nil, fmt.Errorf("invalid model response: nil")
	}
	if len(msg.ChatCompletion.Choices) == 0 {
		return nil, fmt.Errorf("invalid model response: empty choices")
	}
	asmsg := session.contextData.NewAssistant(Message(msg.ChatCompletion.Choices[0].Message.ToParam()))
	for _, plugin := range plugins {
		plugin.OnMessage(session.contextData, asmsg)
	}

	dirty := false

	stage := make([]MessageEntry, 0)

	for _, plugin := range plugins {
		tmp := plugin.OnAssistant(session.contextData, asmsg, *msg, dirty)
		if !dirty && tmp != nil && len(*tmp) > 0 {
			stage = append(stage, *tmp...)
			dirty = true
		}
	}

	if dirty {
		for _, message := range stage {
			for _, plugin := range plugins {
				plugin.OnMessage(session.contextData, message)
			}
		}
		if err := session.toolManager.executionErr; err != nil {
			stopped := session.contextData.NewAssistant(Message(openai.AssistantMessage(err.Error())))
			for _, plugin := range plugins {
				plugin.OnMessage(session.contextData, stopped)
			}
			return nil, err
		}
		resp, err := session.runModel(ctx, modelName, _streaming)
		if err != nil {
			dev.Log("error running model:", err)
			return nil, err
		}
		return session.after(ctx, modelName, _streaming, resp)
	} else {
		return msg, nil
	}
}

func (session *Session) Close() {
	session.lock.Lock()
	defer session.lock.Unlock()
	if session.qa != nil {
		if err := session.qa.Interrupt("session closed before recording a case result"); err != nil {
			dev.Log("persist QA session close:", err)
		}
	}
	session.toolManager.Close()
	session.pluginManager.Close()
	session.contextData.Close()
	session.modelClient.Close()
	if session.qa != nil {
		if err := session.qa.Close(); err != nil {
			dev.Log("close QA ledger:", err)
		}
	}
}

func (session *Session) runModel(ctx context.Context, modelName string, streaming Streaming) (*ModelResponse, error) {
	if session.modelClient.IsChatModel {
		return session.modelClient.RunContext(ctx, session.contextData, modelName, streaming)
	}
	return session.modelClient.RunResponsesContext(ctx, session.contextData, modelName, streaming)
}

func (session *Session) Post(input, modelName string, streaming Streaming) (*ModelResponse, error) {
	return session.PostContext(context.Background(), input, modelName, streaming)
}

func (session *Session) PostContext(ctx context.Context, input, modelName string, streaming Streaming) (response *ModelResponse, postErr error) {
	session.lock.Lock()

	defer session.lock.Unlock()
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	receiptCursor, err := session.qa.ReceiptCursor()
	if err != nil {
		return nil, fmt.Errorf("read exploration evidence cursor: %w", err)
	}
	session.qa.SetProject("")
	finishedQA := false
	finishQA := func() error {
		reason := "model turn ended without a final case result; reconcile before resuming"
		if ctx.Err() != nil {
			reason = "turn canceled; last operation may have unknown side effects"
		} else if postErr != nil {
			reason = "model/tool execution failed before a final case result"
		}
		var finishErr error
		if err := session.qa.Interrupt(reason); err != nil {
			finishErr = errors.Join(finishErr, fmt.Errorf("persist interrupted QA state: %w", err))
		}
		if err := session.qa.CaptureExploration(receiptCursor); err != nil {
			finishErr = errors.Join(finishErr, fmt.Errorf("retain uncurated exploration evidence: %w", err))
		}
		finishedQA = true
		return finishErr
	}
	defer func() {
		if !finishedQA {
			if err := finishQA(); err != nil {
				postErr = errors.Join(postErr, err)
				response = nil
			}
		}
	}()

	input = session.workspace.Decode(input)

	dev.Log("posting input to session:", input)

	session.before(session.contextData.NewUserMsg(input))
	session.applyToolScene(input)
	session.toolManager.beginTurn()
	session.toolManager.SetContext(ctx)
	defer session.toolManager.SetContext(context.Background())
	if err := session.preloadKnowledge(ctx, input); err != nil {
		return nil, err
	}
	if session.toolManager.tools["qa"] != nil {
		var count int
		if err := session.qa.db.QueryRow("SELECT (SELECT count(*) FROM qa_plans)+(SELECT count(*) FROM qa_candidates)").Scan(&count); err != nil {
			return nil, fmt.Errorf("discover execution ledger: %w", err)
		}
		if count > 0 {
			if _, err := session.hostToolCall(ctx, "qa_status", "{}", "qa",
				"宿主读取持久化执行台账；从实际状态恢复，不自动重放未知副作用。"); err != nil {
				return nil, err
			}
		}
	}

	streaming_ := func(chunk ModelChunk) {
		if streaming != nil {
			streaming(chunk)
		}
	}
	resp, err := session.runModel(ctx, modelName, streaming_)
	if err != nil {
		dev.Log("error running model:", err)
		return nil, err
	}

	resp, err = session.after(ctx, modelName, streaming_, resp)
	if err != nil {
		dev.Log("error in after hook:", err)
		return nil, err
	}
	if err := finishQA(); err != nil {
		return nil, err
	}
	if err := session.runAutomaticReview(ctx, modelName, receiptCursor, streaming, 30*time.Second); err != nil {
		return resp, fmt.Errorf("自动经验评审未完成；测试结果已保存，未处理候选保留待下轮：%w", err)
	}
	return resp, nil
}

func (session *Session) install(config Config) {
	ledger, err := OpenQAStore(session.workspace.SessionDir())
	if err != nil {
		panic(fmt.Errorf("initialize QA ledger: %w", err))
	}
	if err := ledger.Recover(); err != nil {
		ledger.Close()
		panic(fmt.Errorf("recover QA ledger: %w", err))
	}
	headerSecrets := remoteMCPSecrets(config.RemoteMcp)
	session.qa = ledger
	session.toolManager.audit = ledger
	session.toolManager.AddTool("qa", &QATool{store: ledger, knowledgePath: config.Knowledge, autoReview: config.AutoReviewKnowledge,
		historyDB: func() *sql.DB {
			if session.contextPlugin == nil {
				return nil
			}
			return session.contextPlugin.db
		},
		restoreEvidencePaths: func(text string) string {
			text = strings.ReplaceAll(text, SESSION_DIR, session.workspace.SessionDir())
			return strings.ReplaceAll(text, SESSION_USER_DIR, session.workspace.SessionUserDir())
		},
		redact: func(text string) string {
			text = session.workspace.Decode(text)
			if len(config.Module.ApiKey) >= 4 {
				text = strings.ReplaceAll(text, config.Module.ApiKey, "[REDACTED]")
			}
			for _, secret := range headerSecrets {
				text = strings.ReplaceAll(text, secret, "[REDACTED]")
			}
			return text
		}})
	contextPlugin := ContextPluginProvider(session.pluginManager)
	session.contextPlugin = contextPlugin.(*ContextPlugin)
	session.pluginManager.AddPlugin(contextPlugin)
	session.pluginManager.AddPlugin(LoopPluginProvider(session.pluginManager))
	session.pluginManager.promptPluginProvider = &DeveloperPromptPlugin{
		pm: session.pluginManager,
	}
	if config.Knowledge != "" {
		knowledge, err := NewKnowledgeTool(config.Knowledge)
		if err != nil {
			panic(fmt.Errorf("initialize project knowledge: %w", err))
		}
		session.knowledge = knowledge
		session.toolManager.AddTool("knowledge", knowledge)
	}
	if config.LocalMcp != nil {
		for key, mcpConfig := range config.LocalMcp {
			tool, err := newMCPTool(session.toolManager, key, mcpConfig.Command, mcpConfig.Args...)
			if err != nil {
				dev.Log("error creating MCP tool:", err)
				continue
			}
			session.toolManager.AddTool(key, tool)
		}
	}

	if config.RemoteMcp != nil {
		for key, mcpConfig := range config.RemoteMcp {
			resolvedCfg := resolveRemoteMCPConfig(session.workspace, mcpConfig)
			if hasUnconfiguredRemoteMCPPlaceholder(resolvedCfg) {
				dev.Log("skipping unconfigured remote MCP:", key)
				continue
			}
			tool, err := newRemoteMCPTool(key, resolvedCfg)
			if err != nil {
				dev.Log("error creating Remote MCP tool:", err)
				continue
			}
			session.toolManager.AddTool(key, tool)
		}
	}

	memoryTool := NewMemoryTool(session.workspace, session.contextPlugin, session.contextData)
	session.toolManager.AddTool(memoryTool.NameSpace(), memoryTool)
	skillLoader := newSkillLoader(config.Skills)
	session.toolManager.AddTool(skillLoader.NameSpace(), skillLoader)

	session.toolSceneMode = config.ToolScene
	sceneTool := NewToolSceneTool(session.toolManager, session.contextData)
	sceneTool.OnLoad = func(family string) {
		if session.extraScenes == nil {
			session.extraScenes = map[string]bool{}
		}
		session.extraScenes[family] = true
	}
	session.sceneTool = sceneTool
	session.toolManager.AddTool(sceneTool.NameSpace(), sceneTool)
}

// applyToolScene 按本轮输入重新下发工具定义。
//
// 只在场景集发生变化时重建：定义排在请求最前面，重建会让前缀缓存失效一次，
// 因此同一任务的多轮之间保持不变。
func (session *Session) applyToolScene(input string) {
	if session.toolManager == nil || session.contextData == nil {
		return
	}
	scenes := mergeToolScenes(resolveToolScenes(session.toolSceneMode, input), session.extraScenes)
	scenes = mergeToolScenes(scenes, session.historyToolScenes())
	scenes = stickyToolScenes(session.toolSceneMode, scenes, session.toolScenes)
	if sameToolScenes(scenes, session.toolScenes) {
		return
	}
	session.toolScenes = scenes
	session.toolManager.InstallToolScene(session.contextData, scenes)
	if session.sceneTool != nil {
		session.sceneTool.SetScenes(scenes)
	}
	dev.Log("[tool-scene] families:", toolSceneNames(scenes), " tools:", len(*session.contextData.Tool()))
}

// historyToolScenes 收集历史里已实际调用过的工具族。
//
// 恢复旧会话时，历史中可能有 playwright 等族的调用与结果；若把这些定义裁掉，
// 请求里就出现「引用了未声明工具」的历史，上游可能直接拒绝。这里一并保留。
func (session *Session) historyToolScenes() map[string]bool {
	if session.toolScenes == nil && session.extraScenes == nil {
		// 尚处于全量下发状态，无需追溯。
		return nil
	}
	scenes := map[string]bool{}
	for _, entry := range *session.contextData.Message() {
		assistant := entry.Message.OfAssistant
		if assistant == nil {
			continue
		}
		for _, call := range assistant.ToolCalls {
			if call.OfFunction == nil {
				continue
			}
			name := call.OfFunction.Function.Name
			for nameSpace, members := range toolFamilyScenes {
				if strings.HasPrefix(name, nameSpace+"_") {
					for _, member := range members {
						scenes[member] = true
					}
				}
			}
		}
	}
	if len(scenes) == 0 {
		return nil
	}
	return scenes
}

func NewSession(sessionDir string, config Config, hook BuilderHook, env map[string]string) *Session {
	dev.Log("create new session")

	workspace := newWorkspace(sessionDir)

	for k, v := range env {
		workspace.SetEnv(k, v)
	}

	modelClient := newModelClient(workspace, config.Module.ApiKey, config.Module.BaseUrl, config.Module.Models, config.Module.IsChatModel)
	modelClient.contextMaxBytes = config.Module.ContextMaxBytes
	modelClient.nonStreamModels = config.Module.NonStreamModels

	contextData := NewSnapshot(workspace)

	toolManager := newToolManager(workspace)

	pluginManager := newPluginManager(workspace, contextData, toolManager)

	currentSession := Session{
		contextData:   contextData,
		pluginManager: pluginManager,
		toolManager:   toolManager,
		modelClient:   &modelClient,
		lock:          sync.Mutex{},
		workspace:     workspace,
	}

	currentSession.install(config)

	if hook != nil {
		hook(toolManager, pluginManager)
	}

	if pluginManager.promptPluginProvider != nil {
		msg := pluginManager.promptPluginProvider.OnPrompt(contextData)
		if msg != nil {
			for _, plugin := range pluginManager.Plugins() {
				plugin.OnMessage(contextData, *msg)
			}
		}
	}
	currentSession.toolManager.InstallTool(currentSession.contextData)
	return &currentSession
}

func ResumeSession(sessionDir string, config Config, hook BuilderHook, env map[string]string) *Session {
	dev.Log("resuming session")
	workspace := newWorkspace(sessionDir)
	for k, v := range env {
		workspace.SetEnv(k, v)
	}
	modelClient := newModelClient(workspace, config.Module.ApiKey, config.Module.BaseUrl, config.Module.Models, config.Module.IsChatModel)
	modelClient.contextMaxBytes = config.Module.ContextMaxBytes
	modelClient.nonStreamModels = config.Module.NonStreamModels
	contextData := NewSnapshot(workspace)
	toolManager := newToolManager(workspace)
	pm := newPluginManager(workspace, contextData, toolManager)
	sess := &Session{
		contextData:   contextData,
		pluginManager: pm,
		toolManager:   toolManager,
		modelClient:   &modelClient,
		lock:          sync.Mutex{},
		workspace:     workspace,
	}
	sess.install(config)
	if hook != nil {
		hook(toolManager, pm)
	}
	plugins := pm.Plugins()
	for _, p := range plugins {
		p.OnRecovery(contextData)
	}
	if msg := pm.promptPluginProvider.OnPrompt(contextData); msg != nil {
		for _, p := range plugins {
			p.OnMessage(contextData, *msg)
		}
	}
	sess.toolManager.InstallTool(sess.contextData)
	return sess
}

type BuilderHook func(toolManager *ToolManager, pluginManager *PluginManager)
