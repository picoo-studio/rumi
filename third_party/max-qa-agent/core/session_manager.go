package core

import (
	"database/sql"
	"os"
	"sync"

	_ "github.com/glebarez/go-sqlite"
)

const CREATE_INDEX_DB_TABLES = `
CREATE TABLE IF NOT EXISTS sessions (
	id INTEGER PRIMARY KEY AUTOINCREMENT,
	name TEXT NOT NULL,
	created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
	path TEXT NOT NULL
);
`

type SessionInfo struct {
	ID        int
	Name      string
	CreatedAt string
}

type SessionManager struct {
	workDir        string
	indexDb        *sql.DB
	activeSessions map[int]*Session
	lock           sync.Mutex
}

func (sm *SessionManager) SessionInfoList() []SessionInfo {
	sm.lock.Lock()
	defer sm.lock.Unlock()
	rows, err := sm.indexDb.Query("SELECT id, name, created_at FROM sessions")
	if err != nil {
		panic(err)
	}
	defer rows.Close()
	var sessionInfos []SessionInfo
	for rows.Next() {
		var si SessionInfo
		err := rows.Scan(&si.ID, &si.Name, &si.CreatedAt)
		if err != nil {
			panic(err)
		}
		sessionInfos = append(sessionInfos, si)
	}
	if err := rows.Err(); err != nil {
		panic(err)
	}
	return sessionInfos
}

func (sm *SessionManager) CreateSession(name string, config Config, env map[string]string, hook BuilderHook) *Session {
	sm.lock.Lock()
	defer sm.lock.Unlock()
	// sm.workDir
	// 在workDir下创建新会话文件夹
	sessionDir, err := os.MkdirTemp(sm.workDir, "session_")
	if err != nil {
		panic(err)
	}
	newSession := NewSession(sessionDir, config, hook, env)

	result, err := sm.indexDb.Exec("INSERT INTO sessions (name, path) VALUES (?, ?)", name, sessionDir)
	if err != nil {
		panic(err)
	}
	lastInsertId, err := result.LastInsertId()
	if err != nil {
		panic(err)
	}

	sm.activeSessions[int(lastInsertId)] = newSession

	return newSession
}

func (sm *SessionManager) ResumeSession(id int, config Config, env map[string]string, hook BuilderHook) *Session {
	sm.lock.Lock()
	defer sm.lock.Unlock()
	row := sm.indexDb.QueryRow("SELECT path FROM sessions WHERE id = ?", id)
	var sessionDir string
	err := row.Scan(&sessionDir)
	if err != nil {
		panic(err)
	}
	resumedSession := ResumeSession(sessionDir, config, hook, env)
	sm.activeSessions[id] = resumedSession
	return resumedSession
}

func (sm *SessionManager) DeleteSession(id int) {
	sm.lock.Lock()
	defer sm.lock.Unlock()
	// 从activeSessions中删除

	if session, exists := sm.activeSessions[id]; exists {
		delete(sm.activeSessions, id)
		session.Close()
	}

	row := sm.indexDb.QueryRow("SELECT path FROM sessions WHERE id = ?", id)
	var sessionDir string
	err := row.Scan(&sessionDir)
	if err != nil {
		panic(err)
	}
	// 删除会话目录
	os.RemoveAll(sessionDir)
	// 从indexDb中删除
	_, err = sm.indexDb.Exec("DELETE FROM sessions WHERE id = ?", id)
	if err != nil {
		panic(err)
	}
}

func NewSessionManager(workDir string) *SessionManager {
	sm := SessionManager{
		workDir:        workDir,
		indexDb:        nil,
		activeSessions: make(map[int]*Session),
		lock:           sync.Mutex{},
	}
	// 判断workdir是否存在，若不存在则创建
	if _, err := os.Stat(workDir); os.IsNotExist(err) {
		err := os.MkdirAll(workDir, os.ModePerm)
		if err != nil {
			panic(err)
		}
	}
	// 初始化indexDb
	indexDbPath := workDir + "/sessions.db"
	db, err := sql.Open("sqlite", indexDbPath)
	if err != nil {
		panic(err)
	}
	sm.indexDb = db
	_, err = sm.indexDb.Exec(CREATE_INDEX_DB_TABLES)
	if err != nil {
		panic(err)
	}
	return &sm
}
