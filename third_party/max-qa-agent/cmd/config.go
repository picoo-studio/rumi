package main

import (
	"agent/core"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"runtime"
	"strings"
)

func loadConfig(path string) (core.Config, error) {
	config, err := readConfig(path)
	if err != nil {
		return core.Config{}, fmt.Errorf("load config %q: %w", path, err)
	}
	return config, nil
}

func readConfig(path string) (core.Config, error) {
	absolutePath, err := filepath.Abs(path)
	if err != nil {
		return core.Config{}, err
	}
	file, err := os.Open(absolutePath)
	if err != nil {
		return core.Config{}, err
	}
	defer file.Close()

	var config *core.Config
	decoder := json.NewDecoder(file)
	decoder.DisallowUnknownFields()
	if err := decoder.Decode(&config); err != nil {
		return core.Config{}, fmt.Errorf("decode JSON: %w", err)
	}
	if err := decoder.Decode(new(json.RawMessage)); !errors.Is(err, io.EOF) {
		if err == nil {
			return core.Config{}, errors.New("expected a single JSON object")
		}
		return core.Config{}, fmt.Errorf("decode trailing JSON: %w", err)
	}
	if config == nil {
		return core.Config{}, errors.New("expected a JSON object, not null")
	}
	if strings.TrimSpace(config.Module.BaseUrl) == "" || len(config.Module.Models) == 0 {
		return core.Config{}, errors.New("config.module.baseUrl and config.module.models are required")
	}
	for _, model := range config.Module.Models {
		if strings.TrimSpace(model) == "" {
			return core.Config{}, errors.New("config.module.models must not contain empty model names")
		}
		if n := config.Module.ContextMaxBytes; n != 0 && (n < 65536 || n > 32<<20) {
			return core.Config{}, errors.New("config.module.contextMaxBytes must be between 65536 and 33554432, or omitted")
		}
	}
	if strings.TrimSpace(config.Dir) == "" {
		return core.Config{}, errors.New("config.dir is required")
	}
	if err := validateEnv(config.Env); err != nil {
		return core.Config{}, fmt.Errorf("config.env: %w", err)
	}

	baseDir := filepath.Dir(absolutePath)
	resolvePath := func(value string) string {
		if value == "" || filepath.IsAbs(value) {
			return value
		}
		return filepath.Join(baseDir, filepath.FromSlash(value))
	}
	config.Dir = resolvePath(config.Dir)
	config.Skills = resolvePath(config.Skills)
	if config.Knowledge != "" {
		if strings.TrimSpace(config.Knowledge) == "" {
			return core.Config{}, errors.New("config.knowledge must not be blank")
		}
		config.Knowledge = resolvePath(config.Knowledge)
		knowledge, err := core.NewKnowledgeTool(config.Knowledge)
		if err != nil {
			return core.Config{}, fmt.Errorf("config.knowledge: %w", err)
		}
		knowledge.Close()
	}
	if config.AutoReviewKnowledge && config.Knowledge == "" {
		return core.Config{}, errors.New("config.autoReviewKnowledge requires config.knowledge")
	}
	for i, directory := range config.ReadOnlyDirs {
		if strings.TrimSpace(directory) == "" {
			return core.Config{}, fmt.Errorf("config.readOnlyDirs[%d] must not be empty", i)
		}
		config.ReadOnlyDirs[i] = resolvePath(directory)
	}
	for name, mcp := range config.LocalMcp {
		if strings.TrimSpace(mcp.Command) == "" {
			return core.Config{}, fmt.Errorf("config.localMcp[%q].command is required", name)
		}
		// Bare commands are looked up in PATH; only explicit paths are resolved.
		if strings.ContainsRune(mcp.Command, '/') || strings.ContainsRune(mcp.Command, filepath.Separator) {
			mcp.Command = core.ResolveMCPCommand(resolvePath(mcp.Command), runtime.GOOS, runtime.GOARCH)
		}
		config.LocalMcp[name] = mcp
	}
	return *config, nil
}
