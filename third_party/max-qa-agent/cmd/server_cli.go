package main

import (
	"agent/builtin"
	"agent/core"
	"agent/extend"
	"context"
	"errors"
	"fmt"
	"log"
	"net"
	"net/http"
	"os"
	"os/exec"
	"os/signal"
	"runtime"
	"syscall"
	"time"
)

func defaultBuilderHook(config core.Config) core.BuilderHook {
	return dynamicBuilderHook(func() core.Config { return config })
}

func dynamicBuilderHook(getConfig func() core.Config) core.BuilderHook {
	return func(tm *core.ToolManager, pm *core.PluginManager) {
		cfg := getConfig()
		tm.AddTool("bash", builtin.NewBashTool(tm))
		buildTool := builtin.NewBuildTool(tm)
		tm.AddTool(buildTool.NameSpace(), buildTool)
		readOnlyDirs := []string{tm.Workspace().SessionDir()}
		if cfg.Skills != "" {
			readOnlyDirs = append(readOnlyDirs, cfg.Skills)
		}
		readOnlyDirs = append(readOnlyDirs, cfg.ReadOnlyDirs...)
		files, err := extend.NewFileTool(tm.Workspace().SessionUserDir(), readOnlyDirs...)
		if err != nil {
			panic(fmt.Errorf("initialize file tools: %w", err))
		}
		tm.AddTool(files.NameSpace(), files)
	}
}

func runServerMode(config core.Config) error {
	return runServerWithOptions(config, "", false)
}

func runServerWithOptions(config core.Config, configPath string, openBrowser bool) error {
	if config.Module.BaseUrl == "" || len(config.Module.Models) == 0 {
		return errors.New("config.module.baseUrl and config.module.models are required")
	}
	handler, err := newSessionServer(config, nil)
	if err != nil {
		return err
	}
	handler.configPath = configPath
	handler.hook = dynamicBuilderHook(handler.currentConfig)
	defer handler.Close()
	listener, err := net.Listen("tcp", "127.0.0.1:8080")
	if err != nil {
		return err
	}
	httpServer := &http.Server{Handler: handler, ReadHeaderTimeout: 10 * time.Second, IdleTimeout: 60 * time.Second}
	ctx, stop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	defer stop()
	result := make(chan error, 1)
	go func() { result <- httpServer.Serve(listener) }()
	url := fmt.Sprintf("http://%s", listener.Addr())
	if configNeedsSetup(config) {
		log.Printf("session server listening on %s (setup required: open in browser for one-click configuration)", url)
	} else {
		log.Printf("session server listening on %s", url)
	}
	if openBrowser {
		launchDefaultBrowser(url)
	}
	select {
	case err := <-result:
		if !errors.Is(err, http.ErrServerClosed) {
			return err
		}
	case <-ctx.Done():
		shutdownCtx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
		defer cancel()
		if err := httpServer.Shutdown(shutdownCtx); err != nil {
			closeErr := httpServer.Close()
			return errors.Join(err, closeErr)
		}
	}
	return nil
}

func launchDefaultBrowser(url string) {
	var cmd *exec.Cmd
	switch runtime.GOOS {
	case "darwin":
		cmd = exec.Command("open", url)
	case "windows":
		cmd = exec.Command("rundll32", "url.dll,FileProtocolHandler", url)
	default:
		if _, err := exec.LookPath("xdg-open"); err == nil {
			cmd = exec.Command("xdg-open", url)
		}
	}
	if cmd != nil {
		_ = cmd.Start()
	}
}
