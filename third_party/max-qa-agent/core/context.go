package core

import (
	"agent/dev"
	"database/sql"
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"sync"

	_ "github.com/glebarez/go-sqlite"
	"github.com/openai/openai-go/v3"
)

type ContextPlugin struct {
	pm   *PluginManager
	db   *sql.DB
	lock sync.Mutex
}

const TABLE_CREATE = `CREATE TABLE IF NOT EXISTS history (
	id INTEGER NOT NULL,
	message TEXT,
	timestamp INTEGER ,
	removed BOOLEAN,
	role TEXT
)`

func (c *ContextPlugin) init() {
	dir := c.pm.Workspace().SessionDir()
	if err := os.MkdirAll(dir, os.ModePerm); err != nil {
		panic(fmt.Errorf("create context directory: %w", err))
	}
	sqlitePath := filepath.Join(dir, "context.db")
	db, err := sql.Open("sqlite", sqlitePath)
	if err != nil {
		panic(err)
	}
	_, err = db.Exec(TABLE_CREATE)
	if err != nil {
		db.Close()
		panic(fmt.Errorf("create context history table: %w", err))
	}
	c.db = db
}

func (c *ContextPlugin) OnRelease(sn *Snapshot) {
	// Implement the logic for handling release here
	c.db.Close()
}

func (c *ContextPlugin) saveHistory(msg MessageEntry) {
	c.lock.Lock()
	defer c.lock.Unlock()
	data, err := json.Marshal(openai.ChatCompletionMessageParamUnion(msg.Message))
	if err != nil {
		panic(fmt.Errorf("serialize history message: %w", err))
	}
	_, err = c.db.Exec(`INSERT INTO history (id, message, timestamp, removed, role) VALUES (?, ?, ?, ?, ?)`,
		msg.ID, string(data), msg.Timestamp, msg.Removed, msg.Role)
	if err != nil {
		panic(fmt.Errorf("save history message %d: %w", msg.ID, err))
	}
}

func (c *ContextPlugin) OnAssistant(sn *Snapshot, msg MessageEntry, resp ModelResponse, readOnly bool) *[]MessageEntry {
	// Implement the logic for handling assistant messages here
	return nil
}

func (c *ContextPlugin) OnMessage(sn *Snapshot, msg MessageEntry) {
	// Implement the logic for handling incoming messages here
	c.saveHistory(msg)
	sn.AddMessage(msg)
}

func (c *ContextPlugin) Dirty(message MessageEntry) {
	_, err := c.db.Exec(`UPDATE history SET removed = ? WHERE id = ?`, message.Removed, message.ID)
	if err != nil {
		panic(fmt.Errorf("mark history message %d as removed: %w", message.ID, err))
	}
}

func (c *ContextPlugin) OnRecovery(sn *Snapshot) {
	dev.Log("starting recovery from context history")
	// Implement the logic for handling recovery here
	rows, err := c.db.Query(`SELECT id, message, timestamp, removed, role FROM history WHERE removed = 0 ORDER BY id ASC`)
	if err != nil {
		panic(fmt.Errorf("query history: %w", err))
	}
	defer rows.Close()

	var messages []MessageEntry
	for rows.Next() {
		var id int64
		var messageData string
		var timestamp int64
		var removed bool
		var role string
		if err := rows.Scan(&id, &messageData, &timestamp, &removed, &role); err != nil {
			panic(fmt.Errorf("scan history row: %w", err))
		}
		var messageUnion openai.ChatCompletionMessageParamUnion
		if err := json.Unmarshal([]byte(messageData), &messageUnion); err != nil {
			panic(fmt.Errorf("deserialize history message: %w", err))
		}
		messages = append(messages, MessageEntry{
			ID:        id,
			Message:   Message(messageUnion),
			Timestamp: timestamp,
			Removed:   removed,
			Role:      role,
		})
		dev.Log("recovery:", id)
	}
	sn.UpdateMessage(&messages)
}

func ContextPluginProvider(pm *PluginManager) Plugin {
	contextPlugin := &ContextPlugin{
		pm:   pm,
		lock: sync.Mutex{},
	}
	contextPlugin.init()
	return contextPlugin
}

func (c *ContextPlugin) HistoryMessage() []MessageEntry {
	c.lock.Lock()
	defer c.lock.Unlock()
	rows, err := c.db.Query(`SELECT id, message, timestamp, removed, role FROM history ORDER BY id ASC`)
	if err != nil {
		panic(fmt.Errorf("query history: %w", err))
	}
	defer rows.Close()
	// Implement the logic for handling session messages here
	var messages []MessageEntry
	for rows.Next() {
		var id int64
		var messageData string
		var timestamp int64
		var removed bool
		var role string
		if err := rows.Scan(&id, &messageData, &timestamp, &removed, &role); err != nil {
			panic(fmt.Errorf("scan history row: %w", err))
		}
		var messageUnion openai.ChatCompletionMessageParamUnion
		if err := json.Unmarshal([]byte(messageData), &messageUnion); err != nil {
			panic(fmt.Errorf("deserialize history message: %w", err))
		}
		messages = append(messages, MessageEntry{
			ID:        id,
			Message:   Message(messageUnion),
			Timestamp: timestamp,
			Removed:   removed,
			Role:      role,
		})
	}
	return messages
}
