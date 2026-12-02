package main

import (
	"errors"
	"flag"
	"log"
	"os"
	"path/filepath"
)

func main() {
	configPath := flag.String("config", "config.json", "Path to the JSON configuration file")
	openBrowser := flag.Bool("open", false, "Open the workspace URL in the default browser after startup")
	serve := flag.Bool("serve", true, "Start the HTTP/WebSocket server (default mode)")
	flag.Parse()
	if !*serve {
		log.Fatal("only server mode is supported; omit -serve or use -serve=true")
	}
	if flag.NArg() != 0 {
		log.Fatal("unexpected positional arguments; use -config to specify the configuration file")
	}

	if err := ensureDefaultConfigFile(*configPath); err != nil {
		log.Fatal(err)
	}
	absConfigPath, err := filepath.Abs(*configPath)
	if err != nil {
		log.Fatal(err)
	}
	config, err := loadConfig(absConfigPath)
	if err != nil {
		log.Fatal(err)
		return
	}
	if err := runServerWithOptions(config, absConfigPath, *openBrowser); err != nil {
		log.Fatal(err)
	}
}

func ensureDefaultConfigFile(configPath string) error {
	if filepath.Clean(configPath) != "config.json" {
		return nil
	}
	if _, err := os.Stat(configPath); err == nil {
		return nil
	} else if !errors.Is(err, os.ErrNotExist) {
		return err
	}
	const examplePath = "config.example.json"
	data, err := os.ReadFile(examplePath)
	if err != nil {
		if !errors.Is(err, os.ErrNotExist) {
			return err
		}
		data = []byte(defaultBootstrapConfigJSON)
	}
	if err := os.WriteFile(configPath, data, 0600); err != nil {
		return err
	}
	log.Printf("initialized %s from template; open http://127.0.0.1:8080 to complete one-click setup", configPath)
	return nil
}
