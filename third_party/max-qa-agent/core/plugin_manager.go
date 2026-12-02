package core

import (
	"agent/dev"
)

type PluginProvider func(pm *PluginManager) Plugin

var promptPluginProvider func(pm *PluginManager) PromptPlugin

type PromptPlugin interface {
	OnPrompt(sn *Snapshot) *MessageEntry
}

type Plugin interface {
	OnAssistant(sn *Snapshot, msg MessageEntry, resp ModelResponse, readOnly bool) *[]MessageEntry
	OnMessage(sn *Snapshot, msg MessageEntry)
	OnRecovery(sn *Snapshot)
	OnRelease(sn *Snapshot)
}

type PluginManager struct {
	plugins              []Plugin
	workspace            *Workspace
	cache                map[string]interface{}
	sn                   *Snapshot
	toolManager          *ToolManager
	promptPluginProvider PromptPlugin
}

func (pm *PluginManager) ToolManager() *ToolManager {
	return pm.toolManager
}

func (pm *PluginManager) Snapshot() *Snapshot {
	return pm.sn
}

func (pm *PluginManager) Workspace() *Workspace {
	return pm.workspace
}

func (pm *PluginManager) AddPlugin(plugin Plugin) {
	pm.plugins = append(pm.plugins, plugin)
	dev.Log("registered plugin:", plugin)
}

func (pm *PluginManager) Plugins() []Plugin {
	return pm.plugins
}

func (pm *PluginManager) Close() {
	for _, plugin := range pm.plugins {
		plugin.OnRelease(pm.sn)
	}
}

func newPluginManager(workspace *Workspace, sn *Snapshot, toolManager *ToolManager) *PluginManager {
	pm := &PluginManager{
		plugins:     []Plugin{},
		workspace:   workspace,
		cache:       make(map[string]interface{}),
		sn:          sn,
		toolManager: toolManager,
	}
	dev.Log("create PluginManager with :", workspace.SessionDir())
	return pm
}
